//! MCP 的配置：写在 `config/security.toml` 的 `[mcp]` 里（未迁移时读旧 `config.toml`）。
//!
//! 总开关默认关。每个服务单独确认：确认记下的是「会运行什么、连到哪里」的指纹（`confirmed_fingerprint`），
//! 和现在的指纹对不上的服务不会启动。所以不管是设置里改的、手改配置文件还是别的程序改的，
//! 只要改了这些内容，就得用户重新确认；只改名字、开放的项目、工具规则、超时这些不用。

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

pub const TRANSPORT_STDIO: &str = "stdio";
pub const TRANSPORT_HTTP: &str = "http";

/// 工具规则：明确允许 / 明确禁止。没有规则的工具每次调用都要问。
pub const RULE_ALLOW: &str = "allow";
pub const RULE_DENY: &str = "deny";

pub const DEFAULT_TIMEOUT_SECS: u32 = 120;
pub const DEFAULT_CALL_BUDGET: u32 = 200;
/// 超过这个数量的 MCP 工具时自动启用延迟发现（`mcp_tool_search` + `mcp_call`），避免静态 Schema 膨胀与击穿前缀缓存。
pub const DEFAULT_DEFER_THRESHOLD: u32 = 24;
/// 即使工具数量未超阈值，所有 MCP 工具 Schema 序列化后超过该字节数也自动启用延迟发现。
pub const DEFAULT_DEFER_SCHEMA_BYTES: usize = 32_000;

/// 服务 ID 的最大长度：它是工具别名的一部分，别名总长受模型接口限制（64 个字符）。
pub const MAX_ID_LEN: usize = 20;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct McpSettings {
    /// 总开关。默认关；关掉就撤下所有 MCP 工具并结束它们的子进程，服务的配置原样保留。
    pub enabled: bool,
    /// 延迟加载阈值：`None` 使用默认阈值（24 个工具或 32 KiB Schema）；`Some(0)` 强制全部直出不延迟；
    /// `Some(n)` 表示超过 `n` 个工具时自动切换为 `mcp_tool_search` + `mcp_call`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defer_threshold: Option<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub servers: Vec<McpServer>,
}

/// 一个 MCP 服务。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct McpServer {
    /// 稳定的短名（小写字母、数字、`-`、`_`），工具别名 `mcp__<server_id>__<工具名>` 里用它。建好之后不改。
    pub server_id: String,
    /// 界面上显示的名字。
    pub name: String,
    /// `stdio`（本机程序）或 `http`（远端地址）。
    pub transport: String,
    pub enabled: bool,
    /// stdio：要运行的程序（名字或绝对路径）。参数分开存，不经过 shell。
    pub command: String,
    pub args: Vec<String>,
    /// 明文放行的环境变量（不要放密钥）。
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub env: IndexMap<String, String>,
    /// 从大结果自己的环境里按名字放行的变量。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub env_passthrough: Vec<String>,
    /// 值存在凭据库里的环境变量名（`mcp:<server_id>:env:<名字>`）。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub secret_env: Vec<String>,
    /// http：服务的地址（MCP 端点）。
    pub url: String,
    /// http：令牌在凭据库里的键。不复用模型服务的密钥。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential_ref: Option<String>,
    /// 在哪些项目里可用（项目 ID）。空表示哪个项目都不可用。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub project_allowlist: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_rules: Vec<McpToolRule>,
    /// 单次调用的超时。
    pub timeout_secs: u32,
    /// 每个会话里最多调用这个服务多少次。
    pub call_budget: u32,
    /// 用户确认过的那一版「会运行什么、连到哪里」的指纹（见 `fingerprint`）。和现在的指纹一样才允许启动。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub confirmed_fingerprint: String,
}

impl Default for McpServer {
    fn default() -> Self {
        Self {
            server_id: String::new(),
            name: String::new(),
            transport: TRANSPORT_STDIO.to_string(),
            enabled: false,
            command: String::new(),
            args: Vec::new(),
            env: IndexMap::new(),
            env_passthrough: Vec::new(),
            secret_env: Vec::new(),
            url: String::new(),
            credential_ref: None,
            project_allowlist: Vec::new(),
            tool_rules: Vec::new(),
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            call_budget: DEFAULT_CALL_BUDGET,
            confirmed_fingerprint: String::new(),
        }
    }
}

/// 对某个工具的明确决定。允许规则绑定工具说明的摘要：服务把工具换了就不再适用；禁止规则只认名字。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct McpToolRule {
    pub tool: String,
    /// `allow` 或 `deny`。
    pub mode: String,
    /// 允许时：当时的工具说明摘要。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub digest: String,
}

impl McpSettings {
    pub fn server(&self, id: &str) -> Option<&McpServer> {
        self.servers.iter().find(|s| s.server_id == id)
    }

    /// 按名字生成一个没被占用的服务 ID。
    pub fn fresh_id(&self, name: &str) -> String {
        let base = slug(name);
        let mut id = base.clone();
        let mut n = 2;
        while self.server(&id).is_some() {
            let suffix = format!("-{n}");
            let keep = MAX_ID_LEN.saturating_sub(suffix.len());
            id = format!("{}{suffix}", base.chars().take(keep).collect::<String>());
            n += 1;
        }
        id
    }
}

/// 名字变成 ID：只留小写字母和数字，其余折成一个 `-`；空了就叫 `server`。
fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out: String = out.trim_matches('-').chars().take(MAX_ID_LEN).collect();
    let out = out.trim_matches('-').to_string();
    if out.is_empty() { "server".to_string() } else { out }
}

/// 凭据库里放令牌的键。
pub fn token_key(server_id: &str) -> String {
    format!("mcp:{server_id}")
}

/// 凭据库里放某个环境变量的值的键。
pub fn env_key(server_id: &str, name: &str) -> String {
    format!("mcp:{server_id}:env:{name}")
}

impl McpServer {
    pub fn is_stdio(&self) -> bool {
        self.transport == TRANSPORT_STDIO
    }

    /// 「会运行什么、连到哪里」的指纹（SHA-256）：程序、参数、环境变量的名字和明文值、地址、令牌的键。
    /// 确认绑定的是它；服务的名字、开放的项目、工具规则、超时、预算不在里面。
    pub fn fingerprint(&self) -> String {
        // IndexMap 保序，转 BTreeMap 保证 env 键序变化不影响「会运行什么」的指纹
        let env_sorted: std::collections::BTreeMap<_, _> = self.env.iter().collect();
        let identity = serde_json::json!([
            self.transport,
            self.command,
            self.args,
            env_sorted,
            self.env_passthrough,
            self.secret_env,
            self.url,
            self.credential_ref,
        ]);
        djg_core::tool::content_digest(identity.to_string().as_bytes())
    }

    /// 用户确认过当前这一版吗。
    pub fn confirmed(&self) -> bool {
        !self.confirmed_fingerprint.is_empty() && self.confirmed_fingerprint == self.fingerprint()
    }

    /// 记下用户确认了现在这一版。
    pub fn confirm(&mut self) {
        self.confirmed_fingerprint = self.fingerprint();
    }

    /// 会运行什么 / 连到哪里：本机程序是命令行，远端是地址的来源（协议、主机、端口）。
    pub fn origin(&self) -> String {
        if self.is_stdio() {
            std::iter::once(self.command.as_str())
                .chain(self.args.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            match reqwest::Url::parse(self.url.trim()) {
                Ok(url) => {
                    let host = url.host_str().unwrap_or("");
                    match url.port() {
                        Some(port) => format!("{}://{host}:{port}", url.scheme()),
                        None => format!("{}://{host}", url.scheme()),
                    }
                }
                Err(_) => self.url.clone(),
            }
        }
    }

    /// 两份配置在「会运行什么、连到哪里」上是不是一样。
    pub fn same_identity(&self, other: &Self) -> bool {
        self.fingerprint() == other.fingerprint()
    }

    pub fn rule_for(&self, tool: &str) -> Option<&McpToolRule> {
        self.tool_rules.iter().find(|rule| rule.tool == tool)
    }

    /// 记下对一个工具的决定（同名的换掉）。
    pub fn set_rule(&mut self, tool: &str, mode: &str, digest: &str) {
        self.tool_rules.retain(|rule| rule.tool != tool);
        self.tool_rules.push(McpToolRule {
            tool: tool.to_string(),
            mode: mode.to_string(),
            digest: digest.to_string(),
        });
    }

    pub fn clear_rule(&mut self, tool: &str) {
        self.tool_rules.retain(|rule| rule.tool != tool);
    }

    /// 配置能不能用。给出的是写给用户看的原因。
    pub fn validate(&self) -> Result<(), String> {
        let id = &self.server_id;
        let id_ok = !id.is_empty()
            && id.len() <= MAX_ID_LEN
            && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
            && !id.starts_with(['-', '_'])
            && !id.contains("__");
        if !id_ok {
            return Err(
                ::djg_l10n::t!("服务 ID「{id}」不合法：只能用小写字母、数字、- 和 _，最长 {max} 个字符；不能以 - 或 _ 开头，也不能含连续的下划线。"; id: id, max: MAX_ID_LEN),
            );
        }
        if self.name.trim().is_empty() {
            return Err(::djg_l10n::t!("请给这个服务起个名字。").into());
        }
        if self.name.chars().count() > 60 {
            return Err(::djg_l10n::t!("名字太长了（最多 60 个字符）。").into());
        }
        if !(5..=3600).contains(&self.timeout_secs) {
            return Err(::djg_l10n::t!("调用超时要在 5 秒到 1 小时之间。").into());
        }
        // 令牌只能是这个服务自己的：不然手改一下配置，就能让服务拿到模型服务的 API Key
        if self.credential_ref.as_ref().is_some_and(|key| *key != token_key(id)) {
            return Err(::djg_l10n::t!("认证令牌只能用这个服务自己的，不能指到别的密钥上。").into());
        }
        match self.transport.as_str() {
            TRANSPORT_STDIO => {
                if self.command.trim().is_empty() {
                    return Err(::djg_l10n::t!("请填写要运行的程序。").into());
                }
                if self.command.contains('\0') || self.args.iter().any(|arg| arg.contains('\0')) {
                    return Err(::djg_l10n::t!("程序和参数里不能有空字符。").into());
                }
                for name in self.env.keys().chain(&self.env_passthrough).chain(&self.secret_env) {
                    check_env_name(name)?;
                }
                if let Some(name) = self.secret_env.iter().find(|name| self.env.contains_key(*name)) {
                    return Err(::djg_l10n::t!("环境变量 {name} 同时写在了明文和密钥里。"; name: name));
                }
            }
            TRANSPORT_HTTP => {
                let url = reqwest::Url::parse(self.url.trim())
                    .map_err(|_| ::djg_l10n::t!("服务地址不是有效的网址：{url}"; url: self.url.trim()))?;
                if !url.username().is_empty() || url.password().is_some() {
                    return Err(::djg_l10n::t!("服务地址里不能带用户名和密码，令牌请填在认证令牌里。").into());
                }
                let host = url.host_str().unwrap_or("");
                let local = host == "localhost" || host == "127.0.0.1" || host == "[::1]" || host == "::1";
                match url.scheme() {
                    "https" => {}
                    "http" if local => {}
                    _ => {
                        return Err(
                            ::djg_l10n::t!("远端服务必须用 https 地址（只有本机的 localhost 可以用 http）。").into()
                        );
                    }
                }
            }
            other => return Err(::djg_l10n::t!("不认识的连接方式：{other}"; other: other)),
        }
        Ok(())
    }
}

fn check_env_name(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let valid = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid {
        return Err(
            ::djg_l10n::t!("环境变量名「{name}」不合法：只能用字母、数字和下划线，且不能以数字开头。"; name: name),
        );
    }
    if !crate::shell_env::can_share_with_agent(name) {
        return Err(::djg_l10n::t!("环境变量 {name} 会改变程序的加载方式，不能传给服务。"; name: name));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stdio(id: &str) -> McpServer {
        McpServer { server_id: id.into(), name: "文件".into(), command: "npx".into(), ..McpServer::default() }
    }

    #[test]
    fn 默认关闭_新服务要先确认() {
        let settings = McpSettings::default();
        assert!(!settings.enabled && settings.servers.is_empty());
        let server = stdio("files");
        assert!(!server.enabled);
        assert!(!server.confirmed(), "a fresh server has not been confirmed");
    }

    #[test]
    fn 配置写进_toml_再读回来一样() {
        let mut settings = McpSettings { enabled: true, ..Default::default() };
        let mut server = stdio("files");
        server.args = vec!["-y".into(), "@scope/server-files".into(), "/tmp/a b".into()];
        server.env.insert("LOG_LEVEL".into(), "debug".into());
        server.env_passthrough.push("HTTPS_PROXY".into());
        server.secret_env.push("API_TOKEN".into());
        server.project_allowlist.push("p1".into());
        server.set_rule("read_file", RULE_ALLOW, "abc");
        server.set_rule("delete_file", RULE_DENY, "");
        settings.servers.push(server);
        settings.servers.push(McpServer {
            server_id: "docs".into(),
            name: "文档".into(),
            transport: TRANSPORT_HTTP.into(),
            url: "https://example.com/mcp".into(),
            credential_ref: Some(token_key("docs")),
            ..McpServer::default()
        });
        let text = toml_edit::ser::to_string_pretty(&settings).unwrap();
        let back: McpSettings = toml_edit::de::from_str(&text).unwrap();
        assert_eq!(back, settings, "{text}");
        // 空的列表和没填的字段不写进文件
        assert!(!text.contains("secret_env = []"), "{text}");
    }

    #[test]
    fn 旧配置里没有_mcp_段也能读() {
        let config: crate::Config = toml_edit::de::from_str("[defaults]\n").unwrap();
        assert!(!config.mcp.enabled && config.mcp.servers.is_empty());
    }

    #[test]
    fn 服务_id_按名字生成_重名加后缀_不超长() {
        let mut settings = McpSettings::default();
        assert_eq!(settings.fresh_id("GitHub MCP!"), "github-mcp");
        assert_eq!(settings.fresh_id("文件服务"), "server", "names without ascii letters fall back");
        settings.servers.push(stdio("github-mcp"));
        assert_eq!(settings.fresh_id("GitHub MCP"), "github-mcp-2");
        let long = settings.fresh_id("a very long server name that keeps going");
        assert!(long.len() <= MAX_ID_LEN, "{long}");
        settings.servers.push(stdio(&long));
        let second = settings.fresh_id("a very long server name that keeps going");
        assert!(second.len() <= MAX_ID_LEN && second != long, "{second}");
        for id in [&long, &second, "github-mcp-2", "server"] {
            assert!(stdio(id).validate().is_ok(), "{id}");
        }
    }

    #[test]
    fn 校验_服务_id_和程序_环境变量() {
        assert!(stdio("files").validate().is_ok());
        for bad in ["", "Files", "-x", "_x", "a__b", "a b", &"x".repeat(MAX_ID_LEN + 1)] {
            assert!(stdio(bad).validate().is_err(), "{bad:?} should be rejected");
        }
        let mut server = stdio("files");
        server.name = "  ".into();
        assert!(server.validate().is_err(), "a service needs a name");
        server.name = "字".repeat(61);
        assert!(server.validate().is_err(), "the name is at most 60 characters");
        server.name = "字".repeat(60);
        assert!(server.validate().is_ok());
        server.command = "  ".into();
        assert!(server.validate().is_err());
        server.command = "npx".into();
        server.args = vec!["a\0b".into()];
        assert!(server.validate().is_err());
        server.args.clear();
        server.env.insert("1BAD".into(), "x".into());
        assert!(server.validate().is_err());
        server.env.clear();
        server.env_passthrough = vec!["DYLD_INSERT_LIBRARIES".into()];
        assert!(server.validate().is_err(), "loader variables must not reach the server");
        server.env_passthrough.clear();
        server.env.insert("TOKEN".into(), "x".into());
        server.secret_env = vec!["TOKEN".into()];
        assert!(server.validate().is_err(), "one name cannot be both plain and secret");
        server.secret_env.clear();
        server.timeout_secs = 1;
        assert!(server.validate().is_err());
    }

    #[test]
    fn 校验_远端地址只许_https_或本机() {
        let remote = |url: &str| McpServer {
            server_id: "docs".into(),
            name: "文档".into(),
            transport: TRANSPORT_HTTP.into(),
            url: url.into(),
            ..McpServer::default()
        };
        assert!(remote("https://example.com/mcp").validate().is_ok());
        assert!(remote("http://localhost:8080/mcp").validate().is_ok());
        assert!(remote("http://127.0.0.1:3000/mcp").validate().is_ok());
        for bad in ["http://example.com/mcp", "ftp://example.com/", "not a url", "https://user:pw@example.com/mcp", ""]
        {
            assert!(remote(bad).validate().is_err(), "{bad:?} should be rejected");
        }
        let mut server = remote("https://example.com:8443/mcp");
        server.transport = "carrier-pigeon".into();
        assert!(server.validate().is_err());
        assert_eq!(remote("https://example.com:8443/mcp/v1?x=1").origin(), "https://example.com:8443");
        assert_eq!(remote("https://example.com/mcp").origin(), "https://example.com");
    }

    #[test]
    fn 校验_令牌只能是服务自己的_不能指到别的密钥() {
        let mut server = McpServer {
            server_id: "docs".into(),
            name: "文档".into(),
            transport: TRANSPORT_HTTP.into(),
            url: "https://example.com/mcp".into(),
            credential_ref: Some(token_key("docs")),
            ..McpServer::default()
        };
        assert!(server.validate().is_ok());
        for foreign in ["deepseek", "mcp:other", "mcp:docs:env:TOKEN", ""] {
            server.credential_ref = Some(foreign.into());
            assert!(server.validate().is_err(), "{foreign:?} must be rejected");
        }
        server.credential_ref = None;
        assert!(server.validate().is_ok());
    }

    #[test]
    fn 会运行什么变了才算身份变了() {
        let base = stdio("files");
        let mut other = base.clone();
        other.name = "改个名".into();
        other.enabled = true;
        other.project_allowlist.push("p1".into());
        other.set_rule("t", RULE_DENY, "");
        other.timeout_secs = 30;
        other.call_budget = 5;
        assert!(base.same_identity(&other), "display, scope, rules and limits are not identity");
        for change in [
            |s: &mut McpServer| s.command = "node".into(),
            |s: &mut McpServer| s.args.push("--x".into()),
            |s: &mut McpServer| {
                s.env.insert("A".into(), "1".into());
            },
            |s: &mut McpServer| s.env_passthrough.push("PATH".into()),
            |s: &mut McpServer| s.secret_env.push("T".into()),
            |s: &mut McpServer| s.url = "https://x".into(),
            |s: &mut McpServer| s.credential_ref = Some("k".into()),
            |s: &mut McpServer| s.transport = TRANSPORT_HTTP.into(),
        ] {
            let mut changed = base.clone();
            change(&mut changed);
            assert!(!base.same_identity(&changed));
        }
    }

    #[test]
    fn 确认绑定指纹_改了会运行什么就失效_别的不影响() {
        let mut server = stdio("files");
        assert!(!server.confirmed());
        server.confirm();
        assert!(server.confirmed());
        let print = server.fingerprint();
        assert_eq!(print.len(), 64, "a full SHA-256, not a short tag: {print}");

        // 名字、开关、开放的项目、工具规则、超时和预算都不是「会运行什么」
        server.name = "改个名".into();
        server.enabled = true;
        server.project_allowlist.push("p1".into());
        server.set_rule("t", RULE_DENY, "");
        server.timeout_secs = 30;
        server.call_budget = 5;
        assert!(server.confirmed());
        assert_eq!(server.fingerprint(), print);

        // 不管怎么改的（设置里、手改配置文件、别的程序），改了会运行什么，原来的确认就作废，要重新确认
        let changes: [fn(&mut McpServer); 9] = [
            |s| s.command = "node".into(),
            |s| s.args.push("--x".into()),
            |s| {
                s.env.insert("A".into(), "1".into());
            },
            |s| s.env_passthrough.push("PATH".into()),
            |s| s.secret_env.push("T".into()),
            |s| s.url = "https://x".into(),
            |s| s.credential_ref = Some("k".into()),
            |s| s.transport = TRANSPORT_HTTP.into(),
            |s| s.confirmed_fingerprint = String::new(),
        ];
        for change in changes {
            let mut changed = server.clone();
            change(&mut changed);
            assert!(!changed.confirmed());
            changed.confirm();
            assert!(changed.confirmed());
        }

        // 参数怎么切开也算：`["a b"]` 和 `["a", "b"]` 是两回事
        let mut joined = stdio("files");
        joined.args = vec!["a b".into()];
        let mut split = stdio("files");
        split.args = vec!["a".into(), "b".into()];
        assert_ne!(joined.fingerprint(), split.fingerprint());

        // 存进配置文件再读回来，确认的状态还在
        let settings = McpSettings { enabled: true, defer_threshold: None, servers: vec![server.clone()] };
        let text = toml_edit::ser::to_string_pretty(&settings).unwrap();
        let back: McpSettings = toml_edit::de::from_str(&text).unwrap();
        assert!(back.servers[0].confirmed(), "{text}");
    }

    #[test]
    fn 工具规则_同名的换掉_可以清除() {
        let mut server = stdio("files");
        server.set_rule("read", RULE_ALLOW, "d1");
        server.set_rule("read", RULE_ALLOW, "d2");
        server.set_rule("drop", RULE_DENY, "");
        assert_eq!(server.tool_rules.len(), 2);
        assert_eq!(server.rule_for("read").map(|r| r.digest.as_str()), Some("d2"));
        server.clear_rule("read");
        assert!(server.rule_for("read").is_none() && server.rule_for("drop").is_some());
    }

    #[test]
    fn 凭据键各服务各变量互不相同_也不会撞上模型服务() {
        assert_eq!(token_key("docs"), "mcp:docs");
        assert_eq!(env_key("docs", "TOKEN"), "mcp:docs:env:TOKEN");
        assert_ne!(env_key("a", "T"), env_key("b", "T"));
        assert!(token_key("docs").contains(':'), "model provider ids never contain a colon");
    }
}
