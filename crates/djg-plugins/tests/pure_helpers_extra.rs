use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use djg_plugins::AppPaths;
use djg_plugins::auditlog::{AuditEntry, AuditKind, AuditLog};
use djg_plugins::billing::ModelRate;
use djg_plugins::config::ConfigStore;
use djg_plugins::export::{TextExportFormat, export_markdown_text, safe_archive_path, zip_deliverables};
use djg_plugins::file_parse::{
    MAX_TEXT_CHARS, ParsedFile, csv_markdown_preview, is_known_document_ext, is_office_preview_ext,
    looks_like_plain_text, parse_file, replace_text_to_new_file,
};
use djg_plugins::pricing::{CatalogPrice, PriceCatalog, parse_free_match_reply};
use djg_plugins::shell_env::{can_share_with_agent, command_shell, is_powershell, user_shell};
use djg_plugins::templates::{MAX_CUSTOM, TemplateStore, blank_template};
use djg_plugins::update_feed::{FEED_BASE, is_newer, platform};
use serde_json::json;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("djg-plugins-{tag}-{}", djg_core::new_id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn 更新源版本比较与平台名边界() {
    assert!(FEED_BASE.starts_with("https://"));
    assert_eq!(
        platform(),
        format!(
            "{}-{}",
            if cfg!(target_os = "macos") {
                "macos"
            } else if cfg!(target_os = "windows") {
                "windows"
            } else {
                "linux"
            },
            if cfg!(target_arch = "aarch64") { "arm64" } else { "x64" }
        )
    );

    assert!(is_newer("1.0.0", "1.0.0-rc.9"));
    assert!(!is_newer("1.0.0-rc.9", "1.0.0"));
    assert!(!is_newer("1.0.0-rc.2", "1.0.0-rc.1"), "预发布序号之间不做 semver 比较");
    assert!(!is_newer("1.0.0+build.2", "1.0.0"));
    assert!(!is_newer("1.0.0+build.2", "1.0.0+build.1"));
    assert!(!is_newer("1.0.0-rc.1+meta", "1.0.0-rc.1"));
    assert!(!is_newer("1.0.0-rc.1+meta", "1.0.0-rc.0"));
    assert!(is_newer("2.0.0", "1.999.999"));
    assert!(!is_newer("01.0.0", "1.0.0"));
    for bad in ["", "1", "1.2", "1.2.3.4", "v1.2.3", "-1.2.3", "1..3"] {
        assert!(!is_newer(bad, "0.1.0"), "非法版本不应判为更新：{bad}");
        assert!(!is_newer("9.9.9", bad), "当前版本非法时不提示更新：{bad}");
    }
    // 空预发布后缀 "-": split_once 将其视为预发布版本。
    assert!(!is_newer("1.0.0-", "1.0.0"));
    assert!(is_newer("1.0.0-", "0.9.0"));
}

#[test]
fn shell环境变量分享名单与shell选择纯函数() {
    assert!(can_share_with_agent("PATH"));
    assert!(can_share_with_agent("HTTPS_PROXY"));
    assert!(can_share_with_agent("CUSTOM_FLAG"));
    for blocked in [
        "ENV",
        "BASH_ENV",
        "ZDOTDIR",
        "SHELLOPTS",
        "DYLD_INSERT_LIBRARIES",
        "DYLD_LIBRARY_PATH",
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
    ] {
        assert!(!can_share_with_agent(blocked), "{blocked} 不应允许直接放行给 Agent");
    }
    assert!(can_share_with_agent("ld_preload"), "非 Windows 下小写环境变量名不同");

    assert!(is_powershell("powershell.exe"));
    assert!(is_powershell("POWERSHELL"));
    assert!(is_powershell("/usr/local/bin/pwsh"));
    assert!(is_powershell("pwsh-preview"));
    assert!(!is_powershell("/bin/bash"));
    assert!(!is_powershell("/bin/zsh"));
    assert!(!is_powershell("sh"));

    let shell = user_shell();
    let (program, args) = command_shell();
    assert_eq!(program, shell);
    if cfg!(windows) {
        assert!(!args.is_empty());
    } else if shell.ends_with("/zsh") {
        assert_eq!(args, vec!["-f".to_string(), "-c".to_string()]);
    } else {
        assert_eq!(args, vec!["-c".to_string()]);
    }
}

#[test]
fn 纯文本嗅探与文件解析边界() {
    assert!(!looks_like_plain_text(b""));
    assert!(looks_like_plain_text("中文文本\n".as_bytes()));
    assert!(!looks_like_plain_text(b"abc\0def"));
    assert!(!looks_like_plain_text(b"MZhello"));
    assert!(!looks_like_plain_text(b"PK\x03\x04rest"));
    assert!(!looks_like_plain_text(b"\x89PNG\r\n\x1a\nhello"));
    assert!(!looks_like_plain_text(b"%PDF-1.7\n"));

    // 8 KiB 采样末尾截断多字节 UTF-8 字符：完整前缀合法且尾部不足一个字符，仍判为文本。
    let mut boundary = vec![b'a'; 8190];
    boundary.extend_from_slice("中".as_bytes());
    assert!(looks_like_plain_text(&boundary));
    let mut invalid = boundary.clone();
    invalid[100] = 0xff;
    assert!(!looks_like_plain_text(&invalid));
    assert!(!looks_like_plain_text(b"\xff\xfe\xfa"));

    assert!(is_known_document_ext(Path::new("A.DOCX")));
    assert!(is_known_document_ext(Path::new("notes.md")));
    assert!(is_known_document_ext(Path::new("a.pdf")));
    assert!(!is_known_document_ext(Path::new("a.png")));
    assert!(!is_known_document_ext(Path::new("noext")));
    assert!(is_office_preview_ext(Path::new("x.doc")) && is_office_preview_ext(Path::new("x.XLSX")));
    assert!(!is_office_preview_ext(Path::new("x.csv")) && !is_office_preview_ext(Path::new("x.txt")));

    let temp = TempDir::new("parse");
    let bom = temp.0.join("bom.txt");
    fs::write(&bom, [0xEF, 0xBB, 0xBF].into_iter().chain("你好".bytes()).collect::<Vec<_>>()).unwrap();
    let parsed = parse_file(&bom).unwrap();
    assert_eq!(parsed.kind, "text");
    assert_eq!(parsed.text, "你好");
    assert!(!parsed.truncated);

    let md = temp.0.join("a.md");
    fs::write(&md, "  # 标题  \n").unwrap();
    let parsed = parse_file(&md).unwrap();
    assert_eq!(parsed.kind, "markdown");
    assert_eq!(parsed.text, "# 标题");

    let makefile = temp.0.join("Makefile");
    fs::write(&makefile, "all:\n\techo hi").unwrap();
    assert!(parse_file(&makefile).is_ok());

    let lossy = temp.0.join("lossy.txt");
    fs::write(&lossy, b"hi\xffthere").unwrap();
    assert!(parse_file(&lossy).is_ok());
    let binary_unknown = temp.0.join("data.custombin");
    fs::write(&binary_unknown, b"\x00\xff\xfebinary").unwrap();
    assert!(parse_file(&binary_unknown).is_err());

    let empty = temp.0.join("empty.txt");
    fs::write(&empty, b"").unwrap();
    assert!(parse_file(&empty).is_err());
    assert!(parse_file(&temp.0).is_err());
    assert!(parse_file(&temp.0.join("missing.txt")).is_err());

    let long = temp.0.join("long.txt");
    fs::write(&long, "a".repeat(MAX_TEXT_CHARS + 20)).unwrap();
    let truncated = parse_file(&long).unwrap();
    assert!(truncated.truncated && truncated.text.chars().count() == MAX_TEXT_CHARS);
    assert!(truncated.to_context_block().contains("</file>"));

    let named = ParsedFile { name: "a\"b.md".into(), kind: "markdown".into(), text: "body".into(), truncated: false };
    let block = named.to_context_block();
    assert!(block.starts_with("<file name=\"a'b.md\" type=\"markdown\">"));
}

#[test]
fn csv预览转义缺列空表头与行列上限() {
    let out = csv_markdown_preview("\u{FEFF},B,,\r\n1,\"x|y\",,\r\n\"多\r\n行\",\"引\"\"号\",,\r\n,,\r\n", ',');
    let lines: Vec<&str> = out.lines().collect();
    assert!(lines[0].starts_with("| 列 1 | B |"), "空表头补列名且去掉全空尾列：{}", lines[0]);
    assert_eq!(lines[1], "| --- | --- |");
    assert!(out.contains("| 1 | x\\|y |"));
    assert!(out.contains("多 行") && out.contains("引\"号"), "单元格内换行折空格且双引号还原：{out}");
    assert!(!out.contains("\n|  |  |"), "全空行应跳过");

    let tsv = csv_markdown_preview("a\tb\n1\t2", '\t');
    assert!(tsv.starts_with("| a | b |"));

    let empty = csv_markdown_preview(" , \n\n", ',');
    assert!(!empty.contains("| --- |"));

    let mut many_rows = String::from("n\n");
    for i in 0..2005 {
        many_rows.push_str(&format!("{i}\n"));
    }
    let rows_out = csv_markdown_preview(&many_rows, ',');
    assert_eq!(rows_out.matches("| --- |").count(), 1);
    assert_eq!(rows_out.lines().filter(|l| l.starts_with("| ")).count() - 2, 2000, "最多输出 2000 行数据");

    let wide = (0..70).map(|i| format!("h{i}")).collect::<Vec<_>>().join(",") + "\n";
    let wide_out = csv_markdown_preview(&wide, ',');
    assert_eq!(wide_out.lines().next().unwrap().matches('|').count() - 1, 64, "最多输出 64 列");
}

#[test]
fn 替换文字另存前的参数保护顺序() {
    let temp = TempDir::new("replace-guards");
    let docx = temp.0.join("a.docx");
    fs::write(&docx, b"not-a-real-docx").unwrap();
    let other_ext = temp.0.join("b.pptx");
    let txt_out = temp.0.join("out.txt");

    assert!(replace_text_to_new_file(&temp.0.join("a.txt"), &txt_out, "x", "y").is_err());
    assert!(replace_text_to_new_file(&docx, &other_ext, "x", "y").is_err());
    assert!(replace_text_to_new_file(&docx, &temp.0.join("c.docx"), "", "y").is_err());
    assert!(replace_text_to_new_file(&temp.0.join("missing.docx"), &temp.0.join("out.docx"), "x", "y").is_err());
    // 同路径（含 ./ 别名）与已存在目标文件都在打开解析前拒绝，原字节不变。
    assert!(replace_text_to_new_file(&docx, &temp.0.join("./a.docx"), "x", "y").is_err());

    let existing_out = temp.0.join("existing.docx");
    fs::write(&existing_out, b"keep-me").unwrap();
    assert!(replace_text_to_new_file(&docx, &existing_out, "x", "y").is_err());
    assert_eq!(fs::read(&existing_out).unwrap(), b"keep-me");
    assert_eq!(fs::read(&docx).unwrap(), b"not-a-real-docx");
}

#[test]
fn 包内路径清洗覆盖盘符与控制字符() {
    assert_eq!(safe_archive_path(r"D:foo\bar.txt", 1), "foo/bar.txt");
    assert_eq!(safe_archive_path(r"\\srv\share\dir\file.txt", 1), "srv/share/dir/file.txt");
    assert_eq!(safe_archive_path(" .. / a / . / .. ", 1), "a");
    assert_eq!(safe_archive_path("a/:\u{1}\n/b.txt", 3), "a/b.txt");
    assert_eq!(safe_archive_path("a/ab:c.txt", 1), "a/abc.txt");
    for raw in ["", "../..", ":..", " / / "] {
        assert_eq!(safe_archive_path(raw, 9), ::djg_l10n::t!("文件-{index}"; index: 9), "{raw}");
    }
}

#[test]
fn markdown导出的标题清洗与zip重名规则() {
    let temp = TempDir::new("export-extra");
    let md = "\n<!-- comment -->\n> ###  我的报告 / 2026：长标题一二三四五六七八九十甲乙丙丁戊己庚辛壬癸\n\n正文";
    let out = export_markdown_text(md, &temp.0.join("md"), TextExportFormat::Markdown).unwrap();
    assert_eq!(fs::read_to_string(&out).unwrap(), md);
    let file_stem = out.file_stem().unwrap().to_string_lossy().to_string();
    let stem = file_stem.rsplit_once('-').unwrap().0.rsplit_once('-').unwrap().0.to_string();
    assert!(stem.chars().count() <= 24 && !stem.is_empty());
    assert!(stem.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_'));
    assert!(!stem.starts_with('-') && !stem.ends_with('-'));
    assert!(stem.starts_with("我的报告"));

    let src_dir = temp.0.join("src");
    fs::create_dir_all(&src_dir).unwrap();
    let p1 = src_dir.join("1.txt");
    let p2 = src_dir.join("2.txt");
    let p3 = src_dir.join("3.txt");
    fs::write(&p1, b"first").unwrap();
    fs::write(&p2, b"second").unwrap();
    fs::write(&p3, b"third").unwrap();
    let missing = src_dir.join("missing.txt");
    let zip_path = zip_deliverables(
        &[
            (p1, "清单.md".into()),
            (p2, "A.txt".into()),
            (p3, "a.txt".into()),
            (src_dir.join("4"), ".cfg".into()),
            (src_dir.join("5"), ".cfg".into()),
            (missing, "missing.txt".into()),
        ],
        &temp.0.join("zips"),
    );
    // 上面 4、5 两个源文件不存在，只打包前三个实际存在的文件；现在补建后再测一次完整计数。
    assert!(zip_path.is_ok());
    let first_zip = zip_path.unwrap();
    let target_dir = first_zip.parent().unwrap();

    fs::write(src_dir.join("4"), b"dot1").unwrap();
    fs::write(src_dir.join("5"), b"dot2").unwrap();
    let zip_path = zip_deliverables(
        &[
            (src_dir.join("1.txt"), "清单.md".into()),
            (src_dir.join("2.txt"), "A.txt".into()),
            (src_dir.join("3.txt"), "a.txt".into()),
            (src_dir.join("4"), ".cfg".into()),
            (src_dir.join("5"), ".cfg".into()),
            (src_dir.join("absent"), "清单.md".into()),
        ],
        target_dir,
    )
    .unwrap();
    assert_ne!(zip_path, first_zip, "连续导出不得覆盖已有 zip");

    let mut archive = zip::ZipArchive::new(fs::File::open(&zip_path).unwrap()).unwrap();
    let mut names = Vec::new();
    for i in 0..archive.len() {
        names.push(archive.by_index(i).unwrap().name().unwrap().into_owned());
    }
    let unique: BTreeSet<_> = names.iter().collect();
    assert_eq!(unique.len(), names.len(), "zip 条目名不重复：{names:?}");
    assert_eq!(names.len(), 6, "5 个真实文件 + 1 个清单（另有 1 个缺失项记入清单但不进包）：{names:?}");
    assert!(names.iter().any(|n| n == "清单.md"));
    assert!(names.iter().any(|n| n != "清单.md" && n.starts_with("清单-")));
    assert!(names.contains(&"A.txt".to_string()) && names.contains(&"a-2.txt".to_string()));
    assert!(names.contains(&".cfg".to_string()) && names.contains(&".cfg-2".to_string()));
    assert!(names.iter().all(|n| !n.contains("..") && !n.starts_with('/') && !n.contains(':')));

    let mut manifest = String::new();
    archive.by_name("清单.md").unwrap().read_to_string(&mut manifest).unwrap();
    assert!(manifest.contains("absent") || manifest.contains("未找到"));

    let leftovers: Vec<_> =
        fs::read_dir(target_dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(leftovers.len(), 2, "目录里只有最终 zip，无 .part 残留：{leftovers:?}");
}

fn price_item(source: &str) -> CatalogPrice {
    CatalogPrice {
        source: source.into(),
        provider_id: source.split('/').next().unwrap_or("p").into(),
        provider_name: "P".into(),
        model_id: source.split('/').nth(1).unwrap_or(source).into(),
        rate: ModelRate {
            provider_id: source.split('/').next().unwrap_or("p").into(),
            model_id: source.split('/').nth(1).unwrap_or(source).into(),
            currency: "USD".into(),
            input: 1_000_000,
            cache_read: 100_000,
            cache_write: 200_000,
            output: 2_000_000,
            confirmed_on: None,
            images_as_input: true,
        },
    }
}

#[test]
fn 免费模型价格回复解析的精确与边界规则() {
    let allowed = vec![price_item("openai/gpt-4"), price_item("anthropic/claude-x")];
    assert_eq!(parse_free_match_reply("  `OPENAI/GPT-4`。 ", &allowed).as_deref(), Some("openai/gpt-4"));
    assert_eq!(
        parse_free_match_reply(r#"{"match":"anthropic/claude-x"}"#, &allowed).as_deref(),
        Some("anthropic/claude-x")
    );
    assert_eq!(parse_free_match_reply("分析如下：\nopenai/gpt-4\n以上。", &allowed).as_deref(), Some("openai/gpt-4"));
    assert_eq!(parse_free_match_reply("选（openai/gpt-4）吧", &allowed).as_deref(), Some("openai/gpt-4"));
    // 紧挨字母数字的前后缀不是完整条目边界，不能误配。
    assert_eq!(parse_free_match_reply("openai/gpt-4o", &allowed), None);
    assert_eq!(parse_free_match_reply("myopenai/gpt-4", &allowed), None);
    for none_text in ["", "  ", "NONE", " null ", "N/A"] {
        assert_eq!(parse_free_match_reply(none_text, &allowed), None);
    }
    assert_eq!(parse_free_match_reply("openai/gpt-4", &[]), None);

    let cat = PriceCatalog::bundled();
    assert!(cat.search("", 0).is_empty());
    assert!(cat.candidates_for("openai", "", "gpt-5.4-nano", 0).is_empty());
    let m = cat.lookup("openai", "https://api.openai.com/v1", "GPT-5.4-NANO");
    assert!(m.is_some(), "模型 id 查询忽略大小写");
    if let Some(m) = m {
        assert_eq!(m.rate.provider_id, "openai");
        assert!(cat.rate_for("openai", "https://api.openai.com/v1", "GPT-5.4-NANO").is_some());
    }
    let candidates = cat.candidates_for("relay", "https://relay.invalid", "gpt-5.4-nano", 5);
    assert!(candidates.len() <= 5);
    let sources: BTreeSet<_> = candidates.iter().map(|c| &c.source).collect();
    assert_eq!(sources.len(), candidates.len());
    assert!(candidates.iter().all(|c| c.rate.input > 0 || c.rate.output > 0));
}

#[test]
fn 回归_免费模型价格回复子串不应跨连字符点号误配() {
    let allowed = vec![price_item("openai/gpt-4")];
    let wrong: Vec<_> = ["openai/gpt-4-turbo", "推荐使用 openai/gpt-4.1"]
        .into_iter()
        .filter(|reply| parse_free_match_reply(reply, &allowed).is_some())
        .collect();
    assert!(wrong.is_empty(), "不应把相近型号误配为 openai/gpt-4，实际误配输入：{wrong:?}");
}

#[tokio::test]
async fn 价格目录本地缓存离线加载与损坏回退() {
    let temp = TempDir::new("price-cache");
    let cache = temp.0.join("prices.json");
    fs::write(
        &cache,
        serde_json::to_vec(&json!({
            "custom-provider": {
                "name": "Custom Provider",
                "api": "https://api.custom-cache.invalid/v1",
                "models": {
                    "cache-model-x": {
                        "cost": { "input": 1.5, "output": 3.0 }
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let cat = PriceCatalog::open_with_cache(cache.clone(), tokio::runtime::Handle::current());
    assert_eq!(cat.revision(), 2, "有效缓存替换内置索引时递增版本");
    let hit = cat.lookup("custom-provider", "https://api.custom-cache.invalid/v1", "cache-model-x").unwrap();
    assert_eq!(hit.rate.input, 1_500_000);
    assert_eq!(hit.rate.output, 3_000_000);
    assert_eq!(hit.rate.cache_read, 1_500_000, "未写 cache_read 时默认跟随 input");
    let mapped = cat.rate_by_source("custom-provider/cache-model-x", "other-provider", "renamed-model").unwrap();
    assert_eq!(mapped.provider_id, "other-provider");
    assert_eq!(mapped.model_id, "renamed-model");
    assert_eq!(mapped.input, 1_500_000);

    fs::write(&cache, b"{not json").unwrap();
    let fallback = PriceCatalog::open_with_cache(cache, tokio::runtime::Handle::current());
    assert_eq!(fallback.revision(), 1);
    assert!(fallback.lookup("custom-provider", "https://api.custom-cache.invalid/v1", "cache-model-x").is_none());
    assert!(fallback.lookup("openai", "", "gpt-5.4-nano").is_some(), "损坏缓存回退到内置价格快照");
}

#[test]
fn 模板跨实例同步数量上限与文件锁() {
    use djg_core::template::Code;

    let temp = TempDir::new("templates-extra");
    let file = temp.0.join("workflow_templates.json");
    let a = TemplateStore::open_file(file.clone());
    let b = TemplateStore::open_file(file.clone());

    a.save(blank_template("shared-one")).unwrap();
    assert!(b.get("shared-one").is_none(), "未 reload 前内存视图保持打开时快照");
    b.reload();
    assert!(b.get("shared-one").is_some());

    // 补足到 MAX_CUSTOM 后第 MAX_CUSTOM+1 个被拒绝且不写入。
    for i in 1..MAX_CUSTOM {
        a.save(blank_template(&format!("tpl-{i}"))).unwrap();
    }
    let err = a.save(blank_template("one-too-many")).unwrap_err();
    assert!(err.iter().any(|p| p.code == Code::Limit), "{err:?}");
    assert!(a.get("one-too-many").is_none());
    assert_eq!(a.list().iter().filter(|e| !e.builtin).count(), MAX_CUSTOM);

    // 跨进程文件锁被占用时修改已有模板也失败且不改变文件；解锁后同一修改可成功。
    let before = fs::read(&file).unwrap();
    let lock_path = file.with_extension("lock");
    let lock_file =
        fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&lock_path).unwrap();
    lock_file.try_lock().unwrap();
    let mut edited = a.get("shared-one").unwrap().template;
    edited.name = "改名后".into();
    let locked_err = a.save(edited.clone()).unwrap_err();
    assert!(!locked_err.is_empty());
    assert_eq!(fs::read(&file).unwrap(), before);
    drop(lock_file);
    let saved = a.save(edited).unwrap();
    assert_eq!(saved.revision, 2);
    assert_eq!(a.list().iter().filter(|e| !e.builtin).count(), MAX_CUSTOM);
}

#[test]
fn 审计日志多字节截断排序清理与容错读取() {
    let temp = TempDir::new("audit-extra");
    let paths = AppPaths::at(temp.0.join("data"));
    let config = ConfigStore::open(paths.clone());
    let log = AuditLog::new(config.clone(), &paths);

    assert_eq!(log.policy().max_body_bytes(), Some(config.get().audit.max_body_kb as usize * 1024));
    assert!(log.policy().max_body_bytes().is_some());
    let disabled_rev = log.revision();
    log.record(AuditEntry { summary: "off".into(), ..Default::default() });
    assert_eq!(log.revision(), disabled_rev);
    assert!(!log.file_path().exists());

    config
        .update(|c| {
            c.audit.enabled = true;
            c.audit.max_entries = 3;
            c.audit.max_age_days = 0;
            c.audit.max_storage_mb = 0;
            c.audit.max_body_kb = 1;
        })
        .unwrap();
    assert_eq!(log.policy().max_storage_bytes(), None);

    for i in 0..5 {
        let detail = if i == 0 { "中".repeat(342) } else { format!("detail-{i}") };
        log.record(AuditEntry {
            id: format!("id-{i}"),
            timestamp_ms: 1_000_000 + i64::from(i),
            kind: AuditKind::ToolCall,
            summary: format!("entry-{i}"),
            detail,
            ..Default::default()
        });
    }
    let all = log.load_recent(10);
    assert_eq!(all.len(), 5);
    assert_eq!(all[0].id, "id-4");
    assert_eq!(all[4].id, "id-0");
    assert!(all[4].detail_truncated && all[4].detail_bytes == 342 * 3);
    assert_eq!(all[4].detail, "中".repeat(341), "截断在多字节字符中间时去掉残缺字符");
    assert_eq!(log.load_recent(2).len(), 2);
    assert_eq!(log.stats().count, 5);

    let pruned = log.prune().unwrap();
    assert_eq!((pruned.removed_entries, pruned.kept_entries), (2, 3));
    let after_prune = log.load_recent(10);
    assert_eq!(after_prune.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), vec!["id-4", "id-3", "id-2"]);

    // 手工追加损坏行：load_recent 跳过坏行且不丢有效顺序。
    let mut f = fs::OpenOptions::new().append(true).open(log.file_path()).unwrap();
    f.write_all(b"{broken json\n\n").unwrap();
    drop(f);
    assert_eq!(log.load_recent(10).len(), 3);

    let rev = log.revision();
    log.clear().unwrap();
    assert!(log.revision() > rev);
    assert!(!log.file_path().exists());
    assert!(log.load_recent(10).is_empty());
    assert_eq!(log.prune().unwrap().removed_entries, 0);

    let labels: BTreeSet<_> =
        [AuditKind::ToolCall, AuditKind::ToolResult, AuditKind::Permission, AuditKind::Config, AuditKind::System]
            .into_iter()
            .map(|k| k.label())
            .collect();
    assert_eq!(labels.len(), 5);

    let cfg_with_zero_body = AuditLog::new(config, &paths).policy();
    assert_eq!(cfg_with_zero_body.max_body_bytes(), Some(1024));
}
