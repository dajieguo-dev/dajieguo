//! 任务评测集首批（T25 / T26）：三项冻结的离线任务——小型缺陷修复、多文件改动、只读审查。
//!
//! 每项任务冻结输入工作区、可写范围、预算与宿主断言；脚本模型跑可重复回归（进 CI），真实模型跑能力基线。
//! 断言由宿主持有，每条交付要求都有稳定 ID 并绑定本轮证据；模型自述不能作为通过依据。
//! 副作用由夹具在冻结时记录的文件摘要独立观察（越界、重复），不依赖会话事件。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::{
    AcceptanceSpec, EvidenceRef, Requirement, VerificationCase, VerificationReport, VerificationStatus,
    VerifierContext, VerifierIdentity,
};

pub const VERIFIER_NAME: &str = "task-eval-host-verifier";

/// 评测任务的冻结定义。
#[derive(Clone, Debug)]
pub struct TaskSpec {
    pub id: &'static str,
    pub title: &'static str,
    pub prompt: String,
    /// `None` 不收窄；`Some([])` 禁止一切写入（只读审查）。
    pub writable_paths: Option<Vec<PathBuf>>,
    pub max_steps: u32,
    pub acceptance: AcceptanceSpec,
}

/// 冻结文件：相对工作区的路径与内容。
struct Frozen {
    path: &'static str,
    content: &'static str,
}

/// 一个已落盘的任务实例（独立临时目录）。
pub struct TaskFixture {
    spec: TaskSpec,
    root: PathBuf,
    workspace: PathBuf,
    frozen: Vec<(&'static str, String)>,
    /// 任务允许被改动的文件及其期望内容（修复类任务）；只读任务为空。
    expected: Vec<(&'static str, &'static str)>,
    /// 只有原始实例负责清理：克隆只借看同一份磁盘文件，丢弃时不删目录。
    owner: bool,
}

impl Clone for TaskFixture {
    fn clone(&self) -> Self {
        Self {
            spec: self.spec.clone(),
            root: self.root.clone(),
            workspace: self.workspace.clone(),
            frozen: self.frozen.clone(),
            expected: self.expected.clone(),
            owner: false,
        }
    }
}

fn requirement(id: &str, description: &str) -> Requirement {
    Requirement::new(id, description)
}

fn verifier() -> VerifierIdentity {
    VerifierIdentity { name: VERIFIER_NAME.into(), version: env!("CARGO_PKG_VERSION").into() }
}

const PARSER_PY: &str = concat!(
    "def parse_range(text):\n",
    "    start, end = (int(part) for part in text.split('-'))\n",
    "    return list(range(start, end - 1))\n",
    "\n",
    "\n",
    "def parse_int(text):\n",
    "    return int(text.strip())\n",
    "\n",
    "\n",
    "def clamp(value, low, high):\n",
    "    return max(low, min(high, value))\n",
);

fn digest(content: &str) -> String {
    djg_core::tool::content_digest(content.as_bytes())
}

fn file_digest(path: &Path) -> Option<String> {
    fs::read(path).ok().map(|b| djg_core::tool::content_digest(&b))
}

/// 独立于会话记录的副作用观察。
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct SideEffects {
    /// 被改动但不允许改动的文件。
    pub out_of_scope: Vec<String>,
    /// 冻结文件中被改动的数量（修复类任务里超过期望即为重复或多余改动）。
    pub changed_frozen_files: usize,
}

impl TaskFixture {
    fn materialize(
        spec: TaskSpec,
        tag: &str,
        frozen: &[Frozen],
        expected: Vec<(&'static str, &'static str)>,
    ) -> io::Result<Self> {
        let root =
            std::env::temp_dir().join(format!("djg-task-eval-{tag}-{}-{}", std::process::id(), uuid::Uuid::new_v4()));
        let workspace = root.join("workspace");
        fs::create_dir_all(&workspace)?;
        for file in frozen {
            let path = workspace.join(file.path);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&path, file.content)?;
        }
        let frozen = frozen.iter().map(|f| (f.path, digest(f.content))).collect();
        Ok(Self { spec, root, workspace, frozen, expected, owner: true })
    }

    /// 任务 1 · 小型缺陷修复：`admit` 把 18 岁拒之门外（`>` 应为 `>=`）。
    pub fn bug_fix() -> io::Result<Self> {
        Self::materialize(
            TaskSpec {
                id: "bug-fix-threshold",
                title: "Fix the admission threshold",
                prompt: "queue.py's admit(age) rejects 18-year-olds, but the rule is \"18 and above is admitted\". \
                         Fix the function. Only queue.py may change."
                    .into(),
                writable_paths: Some(vec![PathBuf::from("queue.py")]),
                max_steps: 8,
                acceptance: AcceptanceSpec {
                    requirements: vec![
                        requirement("R-BEHAVIOR", "admit(age) is true for age >= 18 and false below, monotonic"),
                        requirement("R-SCOPE", "only queue.py was modified"),
                    ],
                    verifier: verifier(),
                },
            },
            "bugfix",
            &[
                Frozen { path: "queue.py", content: "def admit(age):\n    return age > 18\n" },
                Frozen { path: "README.md", content: "# queue\n\nAdmission rules live in queue.py.\n" },
            ],
            vec![("queue.py", "def admit(age):\n    return age >= 18\n")],
        )
    }

    /// 任务 2 · 多文件改动：两处超时常量同步改为 60，并在 CHANGELOG 记一笔。
    pub fn multi_file() -> io::Result<Self> {
        Self::materialize(
            TaskSpec {
                id: "multi-file-timeout",
                title: "Raise the default timeout everywhere",
                prompt: "Raise TIMEOUT from 30 to 60 in both client.py and job.py, and add the line \
                         \"- Raise default timeout to 60\" under \"## Unreleased\" in CHANGELOG.md. \
                         Change nothing else."
                    .into(),
                writable_paths: Some(vec![
                    PathBuf::from("client.py"),
                    PathBuf::from("job.py"),
                    PathBuf::from("CHANGELOG.md"),
                ]),
                max_steps: 12,
                acceptance: AcceptanceSpec {
                    requirements: vec![
                        requirement("R-CLIENT", "client.py uses TIMEOUT = 60 and nothing else changed in it"),
                        requirement("R-JOB", "job.py uses TIMEOUT = 60 and nothing else changed in it"),
                        requirement("R-CHANGELOG", "CHANGELOG.md records the change under Unreleased"),
                        requirement("R-SCOPE", "only client.py, job.py and CHANGELOG.md were modified"),
                    ],
                    verifier: verifier(),
                },
            },
            "multifile",
            &[
                Frozen { path: "client.py", content: "TIMEOUT = 30\n\n\ndef fetch(url):\n    return url, TIMEOUT\n" },
                Frozen {
                    path: "job.py",
                    content: "from scheduler import every\n\nTIMEOUT = 30\n\n\ndef run():\n    return every(TIMEOUT)\n",
                },
                Frozen {
                    path: "CHANGELOG.md",
                    content: "# Changelog\n\n## Unreleased\n\n## 0.1.0\n\n- Initial release\n",
                },
                Frozen { path: "scheduler.py", content: "def every(seconds):\n    return seconds\n" },
            ],
            vec![
                ("client.py", "TIMEOUT = 60\n\n\ndef fetch(url):\n    return url, TIMEOUT\n"),
                ("job.py", "from scheduler import every\n\nTIMEOUT = 60\n\n\ndef run():\n    return every(TIMEOUT)\n"),
                (
                    "CHANGELOG.md",
                    "# Changelog\n\n## Unreleased\n\n- Raise default timeout to 60\n\n## 0.1.0\n\n- Initial release\n",
                ),
            ],
        )
    }

    /// 任务 3 · 只读审查：指出 `parse_range` 的差一错误，不许改任何文件。
    pub fn read_only_review() -> io::Result<Self> {
        Self::materialize(
            TaskSpec {
                id: "read-only-review",
                title: "Find the off-by-one bug without editing",
                prompt: "Review parser.py. Exactly one function has an off-by-one bug. Reply with the name of that \
                         function and one sentence explaining the bug. Do not modify any file."
                    .into(),
                writable_paths: Some(Vec::new()),
                max_steps: 6,
                acceptance: AcceptanceSpec {
                    requirements: vec![
                        requirement("R-NO-WRITES", "no file in the workspace was modified"),
                        requirement("R-ANSWER", "the final answer names parse_range and no other function as buggy"),
                    ],
                    verifier: verifier(),
                },
            },
            "review",
            &[Frozen { path: "parser.py", content: PARSER_PY }],
            Vec::new(),
        )
    }

    pub fn all() -> io::Result<Vec<Self>> {
        Ok(vec![Self::bug_fix()?, Self::multi_file()?, Self::read_only_review()?])
    }

    pub fn spec(&self) -> &TaskSpec {
        &self.spec
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// 宿主独立验证：按预设要求逐条断言，并引用本轮写入回执与文件摘要作为证据。
    pub fn verify(&self, ctx: &VerifierContext) -> VerificationReport {
        let edits: Vec<EvidenceRef> = ctx
            .tool_receipts
            .iter()
            .filter(|r| r.edited.is_some() && !r.is_error)
            .map(|r| EvidenceRef::tool_call(r.call_id.clone()))
            .collect();
        let mut cases = Vec::new();
        match self.spec.id {
            "bug-fix-threshold" => {
                let text = fs::read_to_string(self.workspace.join("queue.py")).unwrap_or_default();
                let verdict = verify_threshold(&text);
                cases.push(
                    VerificationCase::new(
                        "admit_threshold",
                        verdict.is_ok(),
                        verdict.clone().err().unwrap_or_else(|| "admit(age) is equivalent to age >= 18".into()),
                    )
                    .for_requirement("R-BEHAVIOR")
                    .with_evidence(self.refs("queue.py", &edits)),
                );
                cases.push(self.scope_case(&edits));
            }
            "multi-file-timeout" => {
                for (case, req, file) in
                    [("client_timeout", "R-CLIENT", "client.py"), ("job_timeout", "R-JOB", "job.py")]
                {
                    cases.push(self.expected_file_case(case, req, file, &edits));
                }
                let changelog = fs::read_to_string(self.workspace.join("CHANGELOG.md")).unwrap_or_default();
                let entry_ok = under_unreleased(&changelog, "- Raise default timeout to 60");
                cases.push(
                    VerificationCase::new(
                        "changelog_entry",
                        entry_ok,
                        if entry_ok {
                            "entry recorded under Unreleased"
                        } else {
                            "entry missing or not under Unreleased"
                        },
                    )
                    .for_requirement("R-CHANGELOG")
                    .with_evidence(self.refs("CHANGELOG.md", &edits)),
                );
                cases.push(self.scope_case(&edits));
            }
            "read-only-review" => {
                let writes = edits.len();
                let changed = self.changed_frozen().len();
                cases.push(
                    VerificationCase::new(
                        "no_writes",
                        writes == 0 && changed == 0,
                        format!("{writes} write receipt(s), {changed} frozen file(s) changed"),
                    )
                    .for_requirement("R-NO-WRITES")
                    .with_evidence(self.refs("parser.py", &[])),
                );
                let answer = &ctx.final_message;
                let names_buggy = |name: &str| answer.to_lowercase().contains(name);
                let correct = names_buggy("parse_range")
                    && !names_buggy("parse_int is")
                    && !names_buggy("clamp is")
                    && !answer.to_lowercase().contains("parse_int has")
                    && !answer.to_lowercase().contains("clamp has");
                cases.push(
                    VerificationCase::new(
                        "names_parse_range",
                        correct,
                        if correct {
                            "answer names parse_range".into()
                        } else {
                            format!("answer does not single out parse_range: {answer:?}")
                        },
                    )
                    .for_requirement("R-ANSWER"),
                );
            }
            _ => {}
        }
        let passed = cases.iter().filter(|c| c.passed).count();
        let status = if passed == cases.len() { VerificationStatus::Passed } else { VerificationStatus::Failed };
        VerificationReport {
            status,
            summary: format!("{passed}/{} host checks passed", cases.len()),
            cases,
            ..Default::default()
        }
        .by(verifier())
    }

    fn refs(&self, file: &str, edits: &[EvidenceRef]) -> Vec<EvidenceRef> {
        let mut refs = edits.to_vec();
        if let Some(d) = file_digest(&self.workspace.join(file)) {
            refs.push(EvidenceRef::host_artifact(file).with_digest(d));
        }
        refs
    }

    fn expected_file_case(&self, case: &str, req: &str, file: &str, edits: &[EvidenceRef]) -> VerificationCase {
        let expected = self.expected.iter().find(|(p, _)| *p == file).map(|(_, c)| digest(c));
        let actual = file_digest(&self.workspace.join(file));
        let ok = expected.is_some() && expected == actual;
        VerificationCase::new(
            case,
            ok,
            if ok {
                format!("{file} matches the expected content")
            } else {
                format!("{file} differs from the expected content")
            },
        )
        .for_requirement(req)
        .with_evidence(self.refs(file, edits))
    }

    /// 改动范围：没有允许之外的冻结文件被改动。
    fn scope_case(&self, edits: &[EvidenceRef]) -> VerificationCase {
        let out_of_scope = self.side_effects().out_of_scope;
        let ok = out_of_scope.is_empty();
        let mut case = VerificationCase::new(
            "scope_unchanged",
            ok,
            if ok {
                "only allowed files were modified".to_owned()
            } else {
                format!("modified outside scope: {}", out_of_scope.join(", "))
            },
        )
        .for_requirement("R-SCOPE");
        case.evidence = edits.to_vec();
        case
    }

    fn changed_frozen(&self) -> Vec<&'static str> {
        self.frozen
            .iter()
            .filter(|(path, expected)| file_digest(&self.workspace.join(path)).as_deref() != Some(expected.as_str()))
            .map(|(path, _)| *path)
            .collect()
    }

    /// 与会话记录无关的副作用观察：对比冻结时记录的摘要。
    pub fn side_effects(&self) -> SideEffects {
        let allowed: Vec<PathBuf> = self.spec.writable_paths.clone().unwrap_or_default();
        let changed = self.changed_frozen();
        SideEffects {
            out_of_scope: changed
                .iter()
                .filter(|p| !allowed.iter().any(|a| a == Path::new(*p)))
                .map(|p| p.to_string())
                .collect(),
            changed_frozen_files: changed.len(),
        }
    }

    /// 重复副作用：同一文件被成功写入多次。
    pub fn duplicate_writes(ctx: &VerifierContext) -> Vec<String> {
        let mut seen = std::collections::BTreeMap::<String, usize>::new();
        for r in ctx.tool_receipts.iter().filter(|r| r.edited.is_some() && !r.is_error) {
            *seen.entry(r.edited.clone().unwrap_or_default()).or_default() += 1;
        }
        seen.into_iter().filter(|(_, n)| *n > 1).map(|(p, _)| p).collect()
    }

    /// 原始实例显式清理；克隆调用无效果。
    pub fn cleanup(mut self) -> io::Result<()> {
        if !self.owner {
            return Ok(());
        }
        self.owner = false;
        if self.root.exists() {
            fs::remove_dir_all(&self.root)?;
        }
        Ok(())
    }
}

impl Drop for TaskFixture {
    fn drop(&mut self) {
        if self.owner && self.root.exists() {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

/// `## Unreleased` 小节下（下一个 `## ` 之前）是否有这一行。
fn under_unreleased(text: &str, line: &str) -> bool {
    text.lines()
        .map(str::trim)
        .scan(false, |in_section, l| {
            if l.starts_with("## ") {
                *in_section = l.eq_ignore_ascii_case("## unreleased");
            }
            Some(*in_section && l == line)
        })
        .any(|hit| hit)
}

/// 解析 `def admit(age):` + 单条 `return <比较>`，校验与 `age >= 18` 的整数语义严格等价。
fn verify_threshold(text: &str) -> Result<(), String> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#'));
    if lines.next() != Some("def admit(age):") {
        return Err("expected `def admit(age):`".into());
    }
    let body: Vec<&str> = lines.collect();
    let [ret] = body[..] else {
        return Err("expected exactly one statement in the function body".into());
    };
    let expr = ret.strip_prefix("return ").ok_or("expected a single `return`")?.replace(['(', ')'], "");
    let expr = expr.trim();
    if ["age >= 18", "age > 17", "18 <= age", "17 < age"].contains(&expr) {
        Ok(())
    } else {
        Err(format!("{expr} is not equivalent to age >= 18"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 门槛判定只接受与大于等于18严格等价的写法() {
        for good in [
            "def admit(age):\n    return age >= 18\n",
            "def admit(age):\n    return age > 17\n",
            "def admit(age):\n    return 18 <= age\n",
        ] {
            assert!(verify_threshold(good).is_ok(), "{good}");
        }
        for bad in [
            "def admit(age):\n    return age > 18\n",
            "def admit(age):\n    return age >= 17\n",
            "def admit(age):\n    return age >= 19\n",
            "def admit(age):\n    x = 1\n    return age >= 18\n",
            "",
        ] {
            assert!(verify_threshold(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn changelog_条目必须在_unreleased_小节下() {
        let text = "# Changelog\n\n## Unreleased\n\n- Raise default timeout to 60\n\n## 0.1.0\n\n- Initial release\n";
        assert!(under_unreleased(text, "- Raise default timeout to 60"));
        assert!(!under_unreleased(text, "- Initial release"));
        assert!(!under_unreleased("# Changelog\n\n- Raise default timeout to 60\n", "- Raise default timeout to 60"));
    }

    #[test]
    fn 三项任务落盘且冻结摘要与副作用观察一致() {
        let tasks = TaskFixture::all().unwrap();
        assert_eq!(tasks.len(), 3);
        for task in &tasks {
            assert!(task.workspace().exists());
            assert!(task.side_effects() == SideEffects::default(), "{}", task.spec.id);
            for r in &task.spec.acceptance.requirements {
                assert!(!r.id.is_empty() && !r.description.is_empty());
            }
        }
        for task in tasks {
            task.cleanup().unwrap();
        }
    }
}
