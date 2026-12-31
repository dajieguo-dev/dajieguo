//! 命令行文本的粗粒度静态分析：切分子命令、识别只读命令与危险命令。
//!
//! 目标不是完整解析 shell，而是「宁可多问，不可漏放」：任何看不懂的结构
//! （命令替换、heredoc、子 shell、未闭合引号……）都会被标记为 `complex`，
//! 不会被当成只读命令，也不会生成「允许同类」规则。

use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct Segment {
    /// 已去掉引号、前置环境变量赋值、`time/nohup/env` 之类包装后的词。
    pub words: Vec<String>,
    /// 这个子命令的输入来自上一个子命令的管道（`a | b`）。
    pub piped: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Analysis {
    pub segments: Vec<Segment>,
    /// 被展开分析的 `sh -c` / `eval` 外层包装命令段，供禁止规则同时检查外层命令本身。
    pub wrappers: Vec<Segment>,
    /// 含命令替换、heredoc、进程替换、子 shell、未闭合引号等无法静态分析的结构。
    pub complex: bool,
    /// 有写文件的重定向（`> f`、`>> f`；`> /dev/null` 与 `2>&1` 不算）。
    pub writes_file: bool,
}

pub fn analyze(cmd: &str) -> Analysis {
    let mut a = Analysis::default();
    parse_into(cmd, &mut a, 0);
    a
}

struct Scanner {
    words: Vec<String>,
    cur: String,
    in_word: bool,
    next_piped: bool,
}

impl Scanner {
    fn flush_word(&mut self) {
        if self.in_word {
            self.words.push(std::mem::take(&mut self.cur));
            self.in_word = false;
        }
    }

    fn flush_segment(&mut self, a: &mut Analysis, depth: usize, piped_after: bool) {
        self.flush_word();
        let words = std::mem::take(&mut self.words);
        let piped = self.next_piped;
        self.next_piped = piped_after;
        if words.is_empty() {
            return;
        }
        push_segment(normalize(words), piped, a, depth);
    }
}

fn is_assignment(w: &str) -> bool {
    let Some((name, _)) = w.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 去掉环境变量赋值与无副作用的包装命令。
fn normalize(mut w: Vec<String>) -> Vec<String> {
    loop {
        while w.first().is_some_and(|t| is_assignment(t)) {
            w.remove(0);
        }
        let Some(first) = w.first().map(String::as_str) else {
            return w;
        };
        match first {
            "time" | "nohup" | "command" | "exec" | "builtin" | "noglob" | "nocorrect" | "unbuffer" => {
                w.remove(0);
            }
            "env" => {
                w.remove(0);
                while w.first().is_some_and(|t| t.starts_with('-') || is_assignment(t)) {
                    let opt = w.remove(0);
                    if opt == "-u" && !w.is_empty() {
                        w.remove(0);
                    }
                }
            }
            "nice" => {
                w.remove(0);
                if w.first().is_some_and(|t| t == "-n") {
                    w.remove(0);
                    if !w.is_empty() {
                        w.remove(0);
                    }
                } else if w.first().is_some_and(|t| t.starts_with('-') && t[1..].chars().all(|c| c.is_ascii_digit())) {
                    w.remove(0);
                }
            }
            "timeout" => {
                w.remove(0);
                while w.first().is_some_and(|t| t.starts_with('-')) {
                    let opt = w.remove(0);
                    if matches!(opt.as_str(), "-s" | "-k" | "--signal" | "--kill-after") && !w.is_empty() {
                        w.remove(0);
                    }
                }
                if !w.is_empty() {
                    w.remove(0); // 时长
                }
            }
            _ => return w,
        }
    }
}

fn push_segment(words: Vec<String>, piped: bool, a: &mut Analysis, depth: usize) {
    if words.is_empty() {
        return;
    }
    // sh -c '…' / eval '…'：展开里面的脚本继续分析。
    if depth < 2 {
        let name = base_name(&words[0]);
        if matches!(name, "sh" | "bash" | "zsh" | "dash" | "ksh")
            && let Some(pos) = words.iter().position(|t| t.starts_with('-') && !t.starts_with("--") && t.contains('c'))
            && let Some(script) = words.get(pos + 1)
        {
            a.wrappers.push(Segment { words: words.clone(), piped });
            parse_into(script, a, depth + 1);
            return;
        }
        if name == "eval" && words.len() > 1 {
            a.wrappers.push(Segment { words: words.clone(), piped });
            parse_into(&words[1..].join(" "), a, depth + 1);
            return;
        }
    }
    a.segments.push(Segment { words, piped });
}

fn base_name(cmd: &str) -> &str {
    cmd.rsplit('/').next().unwrap_or(cmd)
}

fn read_redirect_target(chars: &[char], i: &mut usize) -> String {
    while *i < chars.len() && (chars[*i] == ' ' || chars[*i] == '\t') {
        *i += 1;
    }
    let mut out = String::new();
    while *i < chars.len() {
        let c = chars[*i];
        if c.is_whitespace() || matches!(c, ';' | '|' | '&' | '<' | '>' | '(' | ')') {
            break;
        }
        if c != '\'' && c != '"' {
            out.push(c);
        }
        *i += 1;
    }
    out
}

fn parse_into(cmd: &str, a: &mut Analysis, depth: usize) {
    let chars: Vec<char> = cmd.chars().collect();
    let len = chars.len();
    let mut s = Scanner { words: Vec::new(), cur: String::new(), in_word: false, next_piped: false };
    let mut i = 0;
    while i < len {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        match c {
            '\\' => {
                match next {
                    Some('\n') | None => {}
                    Some(n) => {
                        s.cur.push(n);
                        s.in_word = true;
                    }
                }
                i += 2;
            }
            '\'' => {
                s.in_word = true;
                i += 1;
                loop {
                    if i >= len {
                        a.complex = true;
                        break;
                    }
                    if chars[i] == '\'' {
                        i += 1;
                        break;
                    }
                    s.cur.push(chars[i]);
                    i += 1;
                }
            }
            '"' => {
                s.in_word = true;
                i += 1;
                loop {
                    if i >= len {
                        a.complex = true;
                        break;
                    }
                    match chars[i] {
                        '"' => {
                            i += 1;
                            break;
                        }
                        '\\' if i + 1 < len => {
                            let n = chars[i + 1];
                            if !matches!(n, '"' | '\\' | '$' | '`') {
                                s.cur.push('\\');
                            }
                            s.cur.push(n);
                            i += 2;
                        }
                        '$' if chars.get(i + 1) == Some(&'(') => {
                            a.complex = true;
                            s.cur.push('$');
                            i += 1;
                        }
                        '`' => {
                            a.complex = true;
                            s.cur.push('`');
                            i += 1;
                        }
                        ch => {
                            s.cur.push(ch);
                            i += 1;
                        }
                    }
                }
            }
            '$' if next == Some('(') => {
                a.complex = true;
                s.cur.push('$');
                s.in_word = true;
                i += 1;
            }
            '`' => {
                a.complex = true;
                s.cur.push('`');
                s.in_word = true;
                i += 1;
            }
            '<' | '>' if next == Some('(') => {
                a.complex = true;
                s.cur.push(c);
                s.in_word = true;
                i += 1;
            }
            '(' | ')' => {
                a.complex = true;
                s.flush_segment(a, depth, false);
                i += 1;
            }
            '<' => {
                if next == Some('<') {
                    a.complex = true; // heredoc / here-string
                    i += 2;
                } else {
                    i += 1;
                }
                if s.in_word && s.cur.chars().all(|ch| ch.is_ascii_digit()) {
                    s.cur.clear();
                    s.in_word = false;
                } else {
                    s.flush_word();
                }
            }
            '>' | '&' if c == '>' || next == Some('>') => {
                // 写重定向：`>`、`>>`、`>|`、`&>`、`&>>`。
                if c == '&' {
                    i += 1;
                }
                if s.in_word && s.cur.chars().all(|ch| ch.is_ascii_digit()) {
                    s.cur.clear();
                    s.in_word = false;
                } else {
                    s.flush_word();
                }
                i += 1; // 第一个 '>'
                if chars.get(i) == Some(&'>') || chars.get(i) == Some(&'|') {
                    i += 1;
                }
                if chars.get(i) == Some(&'&') {
                    i += 1;
                    let target = read_redirect_target(&chars, &mut i);
                    let dup = target == "-" || (!target.is_empty() && target.chars().all(|ch| ch.is_ascii_digit()));
                    if !dup && target != "/dev/null" {
                        a.writes_file = true;
                    }
                } else {
                    let target = read_redirect_target(&chars, &mut i);
                    if target != "/dev/null" {
                        a.writes_file = true;
                    }
                }
            }
            ' ' | '\t' | '\r' => {
                s.flush_word();
                i += 1;
            }
            '\n' | ';' => {
                s.flush_segment(a, depth, false);
                i += 1;
            }
            '&' => {
                s.flush_segment(a, depth, false);
                i += if next == Some('&') { 2 } else { 1 };
            }
            '|' => {
                let step = if matches!(next, Some('|') | Some('&')) { 2 } else { 1 };
                let piped = step == 1 || next == Some('&');
                s.flush_segment(a, depth, piped);
                i += step;
            }
            '#' if !s.in_word => {
                while i < len && chars[i] != '\n' {
                    i += 1;
                }
            }
            ch => {
                s.cur.push(ch);
                s.in_word = true;
                i += 1;
            }
        }
    }
    s.flush_segment(a, depth, false);
}

// ---------------------------------------------------------------- 只读判断

fn lexical_normalize(path: &str) -> std::path::PathBuf {
    let mut out = std::path::PathBuf::new();
    for comp in Path::new(path).components() {
        match comp {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn positional_count(tokens: &[String]) -> usize {
    tokens.iter().skip(1).filter(|t| !t.starts_with('-')).count()
}

const SIMPLE_READONLY: &[&str] = &[
    "ls",
    "cat",
    "head",
    "tail",
    "wc",
    "pwd",
    "echo",
    "printf",
    "which",
    "whereis",
    "type",
    "whoami",
    "id",
    "groups",
    "hostname",
    "uname",
    "arch",
    "sw_vers",
    "uptime",
    "true",
    "false",
    "test",
    "[",
    "stat",
    "file",
    "du",
    "df",
    "basename",
    "dirname",
    "realpath",
    "readlink",
    "cd",
    "seq",
    "expr",
    "sleep",
    "tr",
    "cut",
    "paste",
    "fold",
    "column",
    "rev",
    "tac",
    "nl",
    "od",
    "hexdump",
    "strings",
    "md5",
    "md5sum",
    "shasum",
    "sha1sum",
    "sha256sum",
    "cksum",
    "diff",
    "cmp",
    "comm",
    "jq",
    "printenv",
    "ps",
    "lsof",
    "locale",
    "getconf",
    "cal",
];

fn trusted_dir(cmd: &str) -> bool {
    if !cmd.contains('/') {
        return true;
    }
    // 先做词法归一化，避免 /usr/bin/../tmp/... 靠字符串前缀混进可信目录；Windows 下统一成正斜杠再比对
    let normalized = lexical_normalize(cmd);
    let text = normalized.to_string_lossy().replace('\\', "/");
    ["/bin/", "/usr/bin/", "/usr/local/bin/", "/opt/homebrew/bin/", "/usr/sbin/", "/sbin/"]
        .iter()
        .any(|d| text.starts_with(d))
}

fn git_readonly(t: &[String]) -> bool {
    let mut i = 1;
    while i < t.len() {
        match t[i].as_str() {
            "--no-pager" => i += 1,
            "-C" => i += 2,
            _ => break,
        }
    }
    let Some(sub) = t.get(i).map(String::as_str) else {
        return true;
    };
    let rest = &t[i + 1..];
    if rest.iter().any(|x| x.starts_with("--output") || x == "-o") {
        return false;
    }
    let no_positional =
        |banned: &[&str]| rest.iter().all(|x| x.starts_with('-')) && !rest.iter().any(|x| banned.contains(&x.as_str()));
    match sub {
        "status" | "log" | "show" | "diff" | "blame" | "rev-parse" | "rev-list" | "ls-files" | "ls-tree"
        | "describe" | "shortlog" | "cat-file" | "grep" | "name-rev" | "merge-base" | "show-ref" | "for-each-ref"
        | "count-objects" | "check-ignore" | "diff-tree" | "diff-index" | "diff-files" | "whatchanged" | "var"
        | "cherry" | "range-diff" | "version" | "help" | "show-branch" => true,
        "branch" => no_positional(&[
            "-d",
            "-D",
            "-m",
            "-M",
            "-c",
            "-C",
            "--delete",
            "--move",
            "--copy",
            "-u",
            "--set-upstream-to",
            "--unset-upstream",
            "--edit-description",
            "-f",
            "--force",
        ]),
        "tag" => no_positional(&["-d", "-a", "-s", "-f", "-m", "--delete", "--force", "--annotate", "--sign"]),
        "remote" => rest.is_empty() || matches!(rest[0].as_str(), "-v" | "show" | "get-url"),
        "config" => {
            rest.iter().any(|x| matches!(x.as_str(), "--get" | "--get-all" | "--list" | "-l" | "--get-regexp"))
                && !rest.iter().any(|x| {
                    matches!(
                        x.as_str(),
                        "--add" | "--unset" | "--unset-all" | "--replace-all" | "--edit" | "-e" | "--remove-section"
                    )
                })
        }
        "stash" => matches!(rest.first().map(String::as_str), Some("list") | Some("show")),
        "worktree" => matches!(rest.first().map(String::as_str), Some("list")),
        "reflog" => matches!(rest.first().map(String::as_str), None | Some("show")),
        _ => false,
    }
}

pub fn readonly_segment(t: &[String]) -> bool {
    let cmd = t[0].as_str();
    if !trusted_dir(cmd) {
        return false;
    }
    let name = base_name(cmd);
    if SIMPLE_READONLY.contains(&name) {
        return true;
    }
    match name {
        "sort" => !t.iter().skip(1).any(|x| x.starts_with("-o") || x.starts_with("--output")),
        "uniq" => positional_count(t) <= 1,
        "find" => !t.iter().any(|x| {
            matches!(
                x.as_str(),
                "-exec" | "-execdir" | "-ok" | "-okdir" | "-delete" | "-fprint" | "-fprint0" | "-fprintf" | "-fls"
            )
        }),
        "git" => git_readonly(t),
        "rg" | "grep" | "egrep" | "fgrep" | "ag" => !t.iter().any(|x| x.starts_with("--pre")),
        "date" => !t.iter().skip(1).any(|x| x.starts_with("-s") || x.starts_with("--set")),
        "tree" => !t.iter().skip(1).any(|x| x.starts_with("-o")),
        "cargo" => matches!(
            t.get(1).map(String::as_str),
            Some("metadata") | Some("tree") | Some("--version") | Some("-V") | Some("version")
        ),
        _ => {
            t.len() == 2
                && !cmd.contains('/')
                && matches!(t[1].as_str(), "--version" | "-V" | "-v" | "version" | "--help" | "-h")
        }
    }
}

pub fn is_readonly(a: &Analysis) -> bool {
    !a.complex && !a.writes_file && !a.segments.is_empty() && a.segments.iter().all(|s| readonly_segment(&s.words))
}

// ---------------------------------------------------------------- 危险判断

/// 不管怎么写都算危险的命令，以及原因。原因用当前语言显示，所以是函数不是常量。
fn always_dangerous() -> [(&'static str, &'static str); 59] {
    [
        ("sudo", ::djg_l10n::t!("使用管理员权限")),
        ("doas", ::djg_l10n::t!("使用管理员权限")),
        ("su", ::djg_l10n::t!("切换用户")),
        ("chown", ::djg_l10n::t!("修改文件所有者")),
        ("dd", ::djg_l10n::t!("直接读写磁盘")),
        ("mkfs", ::djg_l10n::t!("格式化磁盘")),
        ("diskutil", ::djg_l10n::t!("操作磁盘")),
        ("hdiutil", ::djg_l10n::t!("操作磁盘映像")),
        ("launchctl", ::djg_l10n::t!("修改系统服务")),
        ("systemctl", ::djg_l10n::t!("修改系统服务")),
        ("service", ::djg_l10n::t!("修改系统服务")),
        ("mount", ::djg_l10n::t!("操作磁盘")),
        ("umount", ::djg_l10n::t!("操作磁盘")),
        ("fdisk", ::djg_l10n::t!("操作磁盘")),
        ("parted", ::djg_l10n::t!("操作磁盘")),
        ("iptables", ::djg_l10n::t!("修改网络设置")),
        ("nft", ::djg_l10n::t!("修改网络设置")),
        ("ufw", ::djg_l10n::t!("修改网络设置")),
        ("passwd", ::djg_l10n::t!("修改系统配置")),
        ("useradd", ::djg_l10n::t!("修改系统配置")),
        ("userdel", ::djg_l10n::t!("修改系统配置")),
        ("usermod", ::djg_l10n::t!("修改系统配置")),
        ("osascript", ::djg_l10n::t!("执行 AppleScript")),
        ("pmset", ::djg_l10n::t!("修改电源设置")),
        ("scutil", ::djg_l10n::t!("修改系统配置")),
        ("networksetup", ::djg_l10n::t!("修改网络设置")),
        ("systemsetup", ::djg_l10n::t!("修改系统设置")),
        ("tccutil", ::djg_l10n::t!("修改隐私权限")),
        ("csrutil", ::djg_l10n::t!("修改系统完整性保护")),
        ("spctl", ::djg_l10n::t!("修改系统安全策略")),
        ("security", ::djg_l10n::t!("访问钥匙串")),
        ("crontab", ::djg_l10n::t!("修改定时任务")),
        ("shutdown", ::djg_l10n::t!("关机或重启")),
        ("reboot", ::djg_l10n::t!("关机或重启")),
        ("halt", ::djg_l10n::t!("关机或重启")),
        ("kill", ::djg_l10n::t!("终止进程")),
        ("killall", ::djg_l10n::t!("终止进程")),
        ("pkill", ::djg_l10n::t!("终止进程")),
        ("ssh", ::djg_l10n::t!("连接远程主机")),
        ("scp", ::djg_l10n::t!("连接远程主机")),
        ("sftp", ::djg_l10n::t!("连接远程主机")),
        ("ftp", ::djg_l10n::t!("连接远程主机")),
        ("nc", ::djg_l10n::t!("原始网络连接")),
        ("ncat", ::djg_l10n::t!("原始网络连接")),
        ("netcat", ::djg_l10n::t!("原始网络连接")),
        ("telnet", ::djg_l10n::t!("原始网络连接")),
        ("aws", ::djg_l10n::t!("操作云服务")),
        ("gcloud", ::djg_l10n::t!("操作云服务")),
        ("az", ::djg_l10n::t!("操作云服务")),
        ("doctl", ::djg_l10n::t!("操作云服务")),
        ("kubectl", ::djg_l10n::t!("操作 Kubernetes 集群")),
        ("helm", ::djg_l10n::t!("操作 Kubernetes 集群")),
        ("terraform", ::djg_l10n::t!("修改基础设施")),
        ("pulumi", ::djg_l10n::t!("修改基础设施")),
        ("heroku", ::djg_l10n::t!("操作云服务")),
        ("flyctl", ::djg_l10n::t!("操作云服务")),
        ("fly", ::djg_l10n::t!("操作云服务")),
        ("vercel", ::djg_l10n::t!("操作云服务")),
        ("netlify", ::djg_l10n::t!("操作云服务")),
    ]
}

const INTERPRETERS: &[&str] =
    &["sh", "bash", "zsh", "dash", "ksh", "python", "python3", "perl", "ruby", "node", "deno", "bun"];

/// 带 `-r`/`-R`/`--recursive` 一类的递归选项。
fn is_recursive(t: &[String]) -> bool {
    t.iter().skip(1).any(|x| {
        x == "--recursive" || (x.starts_with('-') && !x.starts_with("--") && (x.contains('r') || x.contains('R')))
    })
}

/// 返回命令危险的原因；`None` 表示没发现。
pub fn dangerous_reason(a: &Analysis, workspace: &Path) -> Option<String> {
    for (idx, seg) in a.segments.iter().enumerate() {
        let t = &seg.words;
        if t.is_empty() {
            continue;
        }
        let name = base_name(&t[0]);
        if let Some((_, why)) = always_dangerous().iter().find(|(n, _)| *n == name) {
            return Some((*why).to_string());
        }
        // 下载后直接交给解释器执行。
        if INTERPRETERS.contains(&name) && seg.piped && idx > 0 {
            let prev = base_name(&a.segments[idx - 1].words[0]);
            if matches!(prev, "curl" | "wget" | "fetch") {
                return Some(::djg_l10n::t!("下载网络内容并直接执行").to_string());
            }
        }
        match name {
            "rm" | "rmdir" | "unlink" | "shred" => {
                if is_recursive(t) || name == "shred" {
                    for target in t.iter().skip(1).filter(|x| !x.starts_with('-')) {
                        if target.contains('$') || target.contains('`') {
                            return Some(::djg_l10n::t!("递归删除，目标由变量决定").to_string());
                        }
                        if matches!(target.as_str(), "." | ".." | "*" | "./" | "../" | "~" | "/" | "./*" | "/*" | "~/")
                            || target.starts_with("..")
                            || target.starts_with('~')
                        {
                            return Some(::djg_l10n::t!("递归删除工作区根目录或其上级目录").to_string());
                        }
                        if target.starts_with('/')
                            && !djg_core::tool::normalize_path(Path::new(target)).starts_with(workspace)
                        {
                            return Some(::djg_l10n::t!("递归删除工作区之外的路径").to_string());
                        }
                    }
                }
            }
            "chmod" => {
                if t.iter().skip(1).any(|x| x == "-R" || x == "--recursive") {
                    return Some(::djg_l10n::t!("递归修改文件权限").to_string());
                }
            }
            "git" => {
                let mut i = 1;
                while i < t.len() {
                    match t[i].as_str() {
                        "--no-pager" => i += 1,
                        "-C" => i += 2,
                        _ => break,
                    }
                }
                let sub = t.get(i).map(String::as_str).unwrap_or("");
                let rest = &t[(i + 1).min(t.len())..];
                match sub {
                    "push" => return Some(::djg_l10n::t!("推送到远程仓库").to_string()),
                    "reset" if rest.iter().any(|x| x == "--hard") => {
                        return Some(::djg_l10n::t!("丢弃未提交的修改（reset --hard）").to_string());
                    }
                    "clean" => return Some(::djg_l10n::t!("删除未跟踪的文件（git clean）").to_string()),
                    "branch" if rest.iter().any(|x| x == "-D" || x == "--force") => {
                        return Some(::djg_l10n::t!("强制删除分支").to_string());
                    }
                    "filter-branch" | "filter-repo" => return Some(::djg_l10n::t!("改写 Git 历史").to_string()),
                    _ => {}
                }
            }
            "gh" | "glab" => {
                let read_only =
                    t.iter().skip(1).any(|x| matches!(x.as_str(), "view" | "list" | "status" | "diff" | "checks"));
                if !read_only {
                    return Some(::djg_l10n::t!("操作 GitHub/GitLab（可能影响远程仓库）").to_string());
                }
            }
            "npm" | "pnpm" | "yarn" | "cargo" | "bun" | "gem" | "twine" | "poetry" => {
                if t.iter().skip(1).any(|x| x == "publish") {
                    return Some(::djg_l10n::t!("发布软件包").to_string());
                }
                if name != "cargo" && t.iter().skip(1).any(|x| matches!(x.as_str(), "-g" | "--global")) {
                    return Some(::djg_l10n::t!("全局安装软件包").to_string());
                }
            }
            "brew" => {
                if t.get(1).is_some_and(|x| {
                    matches!(
                        x.as_str(),
                        "install"
                            | "uninstall"
                            | "remove"
                            | "upgrade"
                            | "tap"
                            | "untap"
                            | "services"
                            | "link"
                            | "unlink"
                            | "cleanup"
                            | "reinstall"
                    )
                }) {
                    return Some(::djg_l10n::t!("修改 Homebrew 软件").to_string());
                }
            }
            "docker" | "podman" => {
                if t.iter().skip(1).any(|x| matches!(x.as_str(), "push" | "rm" | "rmi" | "prune" | "kill" | "login")) {
                    return Some(::djg_l10n::t!("修改或推送容器资源").to_string());
                }
            }
            "defaults" => {
                if t.get(1).is_some_and(|x| matches!(x.as_str(), "write" | "delete" | "import")) {
                    return Some(::djg_l10n::t!("修改系统偏好设置").to_string());
                }
            }
            "rsync" if t.iter().skip(1).any(|x| x.contains(':') && !x.starts_with('-') && !x.starts_with('/')) => {
                return Some(::djg_l10n::t!("与远程主机同步文件").to_string());
            }
            _ => {}
        }
    }
    None
}

/// `rm -r` 的目标是不是根目录、系统目录、家目录或家目录的上级（带不带结尾的 `/`、`/*` 都算）。
fn wipes_whole_tree(target: &str, home: &Path) -> bool {
    const SYSTEM_DIRS: &[&str] = &[
        "/System",
        "/Library",
        "/Applications",
        "/Users",
        "/Volumes",
        "/usr",
        "/bin",
        "/sbin",
        "/etc",
        "/var",
        "/private",
        "/opt",
        "/boot",
        "/dev",
        "/proc",
        "/sys",
        "/lib",
        "/lib32",
        "/lib64",
        "/srv",
        "/mnt",
        "/media",
        "/snap",
        "/run",
    ];
    let t = target.trim_end_matches('*').trim_end_matches('/');
    if matches!(t, "" | "~" | "$HOME" | "${HOME}") {
        return true;
    }
    // Windows：盘符的根（C:、Git Bash 里的 /c）
    let bytes = t.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
        || bytes.len() == 2 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic()
    {
        return true;
    }
    let p = Path::new(t);
    p.is_absolute() && (SYSTEM_DIRS.iter().any(|d| p == Path::new(d)) || home.starts_with(p))
}

/// 几乎不可能是用户本意、执行了就无法挽回的命令：抹掉根目录或整个家目录、格式化或擦除磁盘。
/// 所有模式都拒绝这些命令。返回的文字接在「这条命令」之后。
pub fn catastrophic_reason(a: &Analysis, homes: &[&Path]) -> Option<&'static str> {
    for seg in &a.segments {
        let mut t: &[String] = &seg.words;
        // 剥掉 sudo/doas 及其选项，看真正要执行的命令。
        while t.first().is_some_and(|w| matches!(base_name(w), "sudo" | "doas")) {
            let mut i = 1;
            while i < t.len() && t[i].starts_with('-') {
                let takes_value = matches!(t[i].as_str(), "-u" | "-g" | "-C" | "-h" | "-p" | "-r" | "-t" | "-D" | "-U");
                i += if takes_value { 2 } else { 1 };
            }
            t = &t[i.min(t.len())..];
        }
        let Some(first) = t.first() else { continue };
        let name = base_name(first);
        match name {
            "rm" if is_recursive(t)
                && t.iter()
                    .skip(1)
                    .filter(|x| !x.starts_with('-'))
                    .any(|x| homes.iter().any(|h| wipes_whole_tree(x, h))) =>
            {
                return Some(::djg_l10n::t!("会删除根目录、系统目录或整个家目录"));
            }
            "dd" if t.iter().any(|x| {
                x.strip_prefix("of=/dev/")
                    .is_some_and(|d| ["disk", "rdisk", "sd", "hd", "nvme", "mmcblk"].iter().any(|p| d.starts_with(p)))
            }) =>
            {
                return Some(::djg_l10n::t!("会直接写入磁盘设备"));
            }
            "diskutil" => {
                let sub = t.get(1).map(|s| s.to_lowercase()).unwrap_or_default();
                let sub2 = t.get(2).map(|s| s.to_lowercase()).unwrap_or_default();
                if ["erase", "partition", "reformat", "secureerase"].iter().any(|p| sub.starts_with(p))
                    || (sub == "apfs" && (sub2.starts_with("delete") || sub2.starts_with("erase")))
                {
                    return Some(::djg_l10n::t!("会擦除或重新分区磁盘"));
                }
            }
            _ if name == "mkfs" || name.starts_with("mkfs.") || name.starts_with("newfs") => {
                return Some(::djg_l10n::t!("会格式化磁盘"));
            }
            _ => {}
        }
    }
    None
}

// ---------------------------------------------------------------- 「允许同类」前缀

const NEVER_PREFIX: &[&str] = &[
    "rm",
    "rmdir",
    "mv",
    "cp",
    "ln",
    "chmod",
    "chown",
    "curl",
    "wget",
    "sh",
    "bash",
    "zsh",
    "dash",
    "ksh",
    "python",
    "python3",
    "perl",
    "ruby",
    "node",
    "deno",
    "bun",
    "eval",
    "exec",
    "xargs",
    "env",
    "find",
    "awk",
    "sed",
    "osascript",
    "open",
    "tee",
    "kill",
    "killall",
    "pkill",
    "source",
    ".",
    "su",
    "sudo",
    "ssh",
    "scp",
    "rsync",
];

fn looks_like_subcommand(t: &str) -> bool {
    let mut cs = t.chars();
    cs.next().is_some_and(|c| c.is_ascii_lowercase())
        && cs.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | ':' | '_'))
}

/// 带多级子命令、全局选项会改变含义的工具。
const MULTI_SUBCOMMAND: &[&str] =
    &["git", "cargo", "docker", "podman", "gh", "glab", "npm", "pnpm", "yarn", "kubectl", "brew", "rustup", "go"];

/// 一个子命令可以记住的「允许同类」前缀；不适合记忆的返回 `None`。
pub fn rule_prefix(words: &[String]) -> Option<Vec<String>> {
    let first = words.first()?;
    if first.contains('/') {
        return None;
    }
    let name = first.as_str();
    if NEVER_PREFIX.contains(&name) {
        return None;
    }
    // 多级子命令的工具，第二个词是选项（`git -c k=v`、`git -C dir`）时不好判断真正的子命令，不记规则。
    if MULTI_SUBCOMMAND.contains(&name) && words.get(1).is_some_and(|t| t.starts_with('-')) {
        return None;
    }
    let mut prefix = vec![name.to_string()];
    if let Some(sub) = words.get(1).filter(|t| looks_like_subcommand(t)) {
        prefix.push(sub.clone());
        if matches!(name, "npm" | "pnpm" | "yarn" | "bun")
            && sub == "run"
            && let Some(script) = words.get(2).filter(|t| !t.starts_with('-') && !t.contains(['/', '$']))
        {
            prefix.push(script.clone());
        }
    }
    Some(prefix)
}

/// 禁止规则用的匹配：比较 `words[0]` 的文件名，并跳过命令名后面的全局选项
/// （`git --no-pager`、`-C <目录>`、`-c k=v`），避免换个写法绕过禁止规则。
pub fn matches_deny_prefix(words: &[String], prefix: &[String]) -> bool {
    if matches_prefix(words, prefix) {
        return true;
    }
    let Some(first) = words.first() else { return false };
    let mut norm = vec![base_name(first).to_string()];
    let mut i = 1;
    while i < words.len() && words[i].starts_with('-') {
        let takes_value = matches!(words[i].as_str(), "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace");
        i += if takes_value { 2 } else { 1 };
    }
    norm.extend(words.iter().skip(i).cloned());
    matches_prefix(&norm, prefix)
}

pub fn matches_prefix(words: &[String], prefix: &[String]) -> bool {
    !prefix.is_empty() && words.len() >= prefix.len() && words.iter().zip(prefix).all(|(a, b)| a == b)
}
