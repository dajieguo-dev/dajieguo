//! `djg gateway`：本地模型 API 网关命令行入口（与桌面端共用 `djg_plugins::gateway`）。

use anyhow::{Result, bail};
use chrono::Utc;
use clap::{Args, Subcommand};
use djg_plugins::App;
use djg_plugins::gateway::{
    CallerAuth, GatewayAuditEventKind, GatewayProtocol, GatewayRunState, GatewaySettings, GatewayUsageQuery,
    build_catalog, create_key_with_expiry, delete_key, set_key_enabled,
};
use indexmap::IndexMap;
use serde_json::json;
use tokio_util::sync::CancellationToken;

#[derive(Args)]
pub struct GatewayArgs {
    #[command(subcommand)]
    pub action: GatewayAction,
}

#[derive(Subcommand)]
pub enum GatewayAction {
    #[command(about = ::djg_l10n::t!("在前台启动本地模型 API 网关，供其他软件调用本软件配置的模型"))]
    Serve(ServeGatewayArgs),
    #[command(about = ::djg_l10n::t!("查看模型 API 网关配置与可用模型统计"))]
    Status(JsonFlagArgs),
    #[command(about = ::djg_l10n::t!("列出网关对外暴露的模型与路由组"))]
    Models(JsonFlagArgs),
    #[command(about = ::djg_l10n::t!("管理网关访问密钥"))]
    Key {
        #[command(subcommand)]
        action: KeyAction,
    },
    #[command(about = ::djg_l10n::t!("查看网关审计明细、永久数值统计与执行老数据压缩"))]
    Audit {
        #[command(subcommand)]
        action: AuditAction,
    },
}

#[derive(Args)]
pub struct ServeGatewayArgs {
    #[arg(long, help = ::djg_l10n::t!("监听地址与端口（如 127.0.0.1:3426；也可设环境变量 DAJIEGUO_GATEWAY_ADDR）"))]
    pub addr: Option<String>,
    #[arg(long, help = ::djg_l10n::t!("允许局域网访问（非本机请求必须携带有效网关密钥）"))]
    pub allow_lan: bool,
    #[arg(long, help = ::djg_l10n::t!("本机回环请求也要求携带有效网关密钥"))]
    pub require_auth: bool,
    #[arg(long = "openai-chat-port", help = ::djg_l10n::t!("为 OpenAI Chat 协议指定独立端口（默认复用主端口）"))]
    pub openai_chat_port: Option<u16>,
    #[arg(long = "openai-responses-port", help = ::djg_l10n::t!("为 OpenAI Responses 协议指定独立端口（默认复用主端口）"))]
    pub openai_responses_port: Option<u16>,
    #[arg(long = "anthropic-port", help = ::djg_l10n::t!("为 Anthropic Messages 协议指定独立端口（默认复用主端口）"))]
    pub anthropic_port: Option<u16>,
    #[arg(long = "gemini-port", help = ::djg_l10n::t!("为 Google Gemini 协议指定独立端口（默认复用主端口）"))]
    pub gemini_port: Option<u16>,
    #[arg(long = "ollama-port", help = ::djg_l10n::t!("为 Ollama 协议指定独立端口（默认复用主端口）"))]
    pub ollama_port: Option<u16>,
    #[arg(long = "disable-protocol", help = ::djg_l10n::t!("临时停用指定协议（可重复：openai_chat | openai_responses | anthropic | gemini | ollama）"))]
    pub disable_protocols: Vec<String>,
}

#[derive(Args)]
pub struct JsonFlagArgs {
    #[arg(long, help = ::djg_l10n::t!("以 JSON 格式输出"))]
    pub json: bool,
}

#[derive(Subcommand)]
pub enum KeyAction {
    #[command(about = ::djg_l10n::t!("列出所有网关密钥（仅展示脱敏前缀）"))]
    List(JsonFlagArgs),
    #[command(about = ::djg_l10n::t!("创建新的网关密钥（明文密钥仅显示一次）"))]
    Add(AddKeyArgs),
    #[command(about = ::djg_l10n::t!("吊销并删除指定网关密钥"))]
    Revoke { id: String },
    #[command(about = ::djg_l10n::t!("启用指定网关密钥"))]
    Enable { id: String },
    #[command(about = ::djg_l10n::t!("停用指定网关密钥"))]
    Disable { id: String },
}

#[derive(Args)]
pub struct AddKeyArgs {
    #[arg(help = ::djg_l10n::t!("密钥名称（用于区分客户端或设备）"))]
    pub name: String,
    #[arg(long = "model", help = ::djg_l10n::t!("允许访问的模型模式（可重复；支持 provider/model、provider/*、group/<id>）"))]
    pub models: Vec<String>,
    #[arg(long = "alias", help = ::djg_l10n::t!("仅对该密钥生效的模型别名（格式：别名=目标模型，可重复）"))]
    pub aliases: Vec<String>,
    #[arg(long = "expires-days", help = ::djg_l10n::t!("可选有效期（天数；不填表示永不过期）"))]
    pub expires_days: Option<u32>,
    #[arg(long, help = ::djg_l10n::t!("以 JSON 格式输出"))]
    pub json: bool,
}

#[derive(Subcommand)]
pub enum AuditAction {
    #[command(about = ::djg_l10n::t!("查看累计数值使用统计（合并永久压缩统计桶与实时明细）"))]
    Summary(AuditSummaryArgs),
    #[command(about = ::djg_l10n::t!("列出近期脱敏审计事件"))]
    List(AuditListArgs),
    #[command(about = ::djg_l10n::t!("清理过期明细并将数值统计压缩入库"))]
    Compact(AuditCompactArgs),
    #[command(about = ::djg_l10n::t!("查看审计存储占用与保留策略"))]
    Stats(JsonFlagArgs),
}

#[derive(Args)]
pub struct AuditSummaryArgs {
    #[arg(long, help = ::djg_l10n::t!("仅统计最近 N 天（不填表示全部历史）"))]
    pub days: Option<u32>,
    #[arg(long, help = ::djg_l10n::t!("按协议过滤"))]
    pub protocol: Option<String>,
    #[arg(long, help = ::djg_l10n::t!("按模型过滤"))]
    pub model: Option<String>,
    #[arg(long, help = ::djg_l10n::t!("按调用方过滤"))]
    pub caller: Option<String>,
    #[arg(long, help = ::djg_l10n::t!("以 JSON 格式输出"))]
    pub json: bool,
}

#[derive(Args)]
pub struct AuditListArgs {
    #[arg(long, default_value_t = 30, help = ::djg_l10n::t!("返回最近多少条记录"))]
    pub limit: usize,
    #[arg(long, help = ::djg_l10n::t!("按事件类型过滤（request | catalog | auth_denied | access_denied | protocol_error | key_lifecycle | listener）"))]
    pub kind: Option<String>,
    #[arg(long, help = ::djg_l10n::t!("以 JSON 格式输出"))]
    pub json: bool,
}

#[derive(Args)]
pub struct AuditCompactArgs {
    #[arg(long, help = ::djg_l10n::t!("将全部现存明细立即压缩为数值统计桶"))]
    pub all: bool,
    #[arg(long, help = ::djg_l10n::t!("以 JSON 格式输出"))]
    pub json: bool,
}

pub async fn run(app: &App, action: GatewayAction) -> Result<i32> {
    match action {
        GatewayAction::Serve(args) => serve(app, args).await,
        GatewayAction::Status(args) => status(app, args.json),
        GatewayAction::Models(args) => models(app, args.json),
        GatewayAction::Key { action } => run_key(app, action),
        GatewayAction::Audit { action } => run_audit(app, action),
    }
}

fn split_host_port(spec: &str) -> Result<(String, u16)> {
    let trimmed = spec.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((host, after)) = rest.split_once("]:") else {
            bail!("{}", ::djg_l10n::t!("监听地址格式无效：{spec}"; spec: spec));
        };
        let port = after.parse::<u16>().map_err(|_| anyhow::anyhow!(::djg_l10n::t!("端口必须在 1 到 65535 之间。")))?;
        GatewaySettings::validate_port(port).map_err(|e| anyhow::anyhow!(e))?;
        return Ok((host.to_string(), port));
    }
    let Some((host, port_str)) = trimmed.rsplit_once(':') else {
        bail!("{}", ::djg_l10n::t!("监听地址格式无效：{spec}"; spec: spec));
    };
    let port = port_str.parse::<u16>().map_err(|_| anyhow::anyhow!(::djg_l10n::t!("端口必须在 1 到 65535 之间。")))?;
    GatewaySettings::validate_port(port).map_err(|e| anyhow::anyhow!(e))?;
    Ok((host.to_string(), port))
}

fn format_bound_url(addr: std::net::SocketAddr) -> String {
    if addr.ip().is_unspecified() { format!("http://127.0.0.1:{}", addr.port()) } else { format!("http://{addr}") }
}

async fn serve(app: &App, args: ServeGatewayArgs) -> Result<i32> {
    let mut gw = app.config.get().gateway.clone();
    if args.allow_lan {
        gw.allow_lan = true;
    }
    if let Some(spec) = args
        .addr
        .or_else(|| std::env::var("DAJIEGUO_GATEWAY_ADDR").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        let (host, port) = split_host_port(&spec)?;
        gw.bind_addr = host;
        gw.port = port;
    }
    for (proto, port_opt) in [
        (GatewayProtocol::OpenAiChat, args.openai_chat_port),
        (GatewayProtocol::OpenAiResponses, args.openai_responses_port),
        (GatewayProtocol::Anthropic, args.anthropic_port),
        (GatewayProtocol::Gemini, args.gemini_port),
        (GatewayProtocol::Ollama, args.ollama_port),
    ] {
        if let Some(p) = port_opt {
            GatewaySettings::validate_port(p).map_err(|e| anyhow::anyhow!(e))?;
            gw.protocols.get_mut(proto).enabled = true;
            gw.protocols.get_mut(proto).port = Some(p);
        }
    }
    for raw in &args.disable_protocols {
        let Some(proto) = GatewayProtocol::parse(raw) else {
            bail!("{}", ::djg_l10n::t!("不支持的协议名：{raw}"; raw: raw));
        };
        gw.protocols.get_mut(proto).enabled = false;
    }

    let planned = gw.planned_listeners();
    if planned.is_empty() {
        bail!("{}", ::djg_l10n::t!("至少需要启用一个协议接口。"));
    }

    let require_auth_override = if args.require_auth { Some(true) } else { None };
    let auth_required = require_auth_override.unwrap_or(gw.require_auth_on_loopback);
    let cancel = CancellationToken::new();

    let started = app
        .gateway
        .bind_and_serve_planned(&planned, require_auth_override, cancel.clone())
        .await
        .map_err(|e| anyhow::anyhow!(e))?;

    let catalog = build_catalog(&app.harness, &app.config, &CallerAuth::Loopback { label: "cli".into() });
    let group_count = catalog.iter().filter(|m| m.is_group).count();
    let model_count = catalog.len().saturating_sub(group_count);

    println!("{}", ::djg_l10n::t!("大结果模型 API 网关已启动（共 {n} 个监听端口）"; n: started.len()));
    let url_for = |target: GatewayProtocol| -> Option<String> {
        started.iter().find(|(s, _)| s.protocols.contains(&target)).and_then(|(s, _)| match s.state {
            GatewayRunState::Running { addr } => Some(format_bound_url(addr)),
            _ => None,
        })
    };
    for (status, _) in &started {
        if let GatewayRunState::Running { addr } = status.state {
            let protos = status.protocols.iter().map(|p| p.label()).collect::<Vec<_>>().join(", ");
            println!("  http://{addr}  [{protos}]");
        }
    }
    println!(
        "{}",
        ::djg_l10n::t!("可用模型：{models} 个 · 路由组：{groups} 个"; models: model_count, groups: group_count)
    );
    let any_non_loopback = started.iter().any(|(s, _)| match s.state {
        GatewayRunState::Running { addr } => !addr.ip().is_loopback(),
        _ => false,
    });
    println!(
        "{}",
        if !any_non_loopback && !auth_required {
            ::djg_l10n::t!("鉴权模式：本机免密（外部或代理请求必须使用网关密钥）")
        } else {
            ::djg_l10n::t!("鉴权模式：必须携带有效网关密钥（Authorization: Bearer sk-djg-…）")
        }
    );
    println!();
    if let Some(u) = url_for(GatewayProtocol::OpenAiChat).or_else(|| url_for(GatewayProtocol::OpenAiResponses)) {
        println!("export OPENAI_BASE_URL={u}/v1");
    }
    if let Some(u) = url_for(GatewayProtocol::Anthropic) {
        println!("export ANTHROPIC_BASE_URL={u}");
    }
    if let Some(u) = url_for(GatewayProtocol::Gemini) {
        println!("export GOOGLE_GEMINI_BASE_URL={u}");
    }
    if let Some(u) = url_for(GatewayProtocol::Ollama) {
        println!("export OLLAMA_HOST={u}");
    }
    println!();
    println!("{}", ::djg_l10n::t!("按 Ctrl+C 停止网关。"));

    let _ = tokio::signal::ctrl_c().await;
    cancel.cancel();
    for (_, task) in started {
        let _ = task.await;
    }
    Ok(0)
}

fn status(app: &App, as_json: bool) -> Result<i32> {
    let cfg = app.config.get();
    let gw = &cfg.gateway;
    let providers = app.harness.providers();
    let model_count: usize = providers.iter().map(|p| p.models.len()).sum();
    let group_count = cfg.routing_groups.iter().filter(|g| g.enabled).count();
    let active_keys = gw.keys.iter().filter(|k| k.enabled).count();
    let planned = gw.planned_listeners();
    let audit_stats = app.gateway.audit().storage_stats();

    if as_json {
        let protocols_json: serde_json::Map<String, serde_json::Value> = GatewayProtocol::ALL
            .into_iter()
            .map(|p| {
                let ep = gw.protocols.get(p);
                (
                    p.as_str().to_string(),
                    json!({
                        "enabled": ep.enabled,
                        "port": ep.port,
                        "effective_port": gw.protocols.effective_port(p, gw.port),
                        "local_url": gw.protocol_local_url(p),
                    }),
                )
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "enabled": gw.enabled,
                "bind_addr": gw.effective_bind_addr(),
                "local_url": gw.local_url(),
                "port": gw.port,
                "allow_lan": gw.allow_lan,
                "require_auth_on_loopback": gw.require_auth_on_loopback,
                "expose_bare_models": gw.expose_bare_models,
                "default_model": gw.default_model.as_ref().map(|m| m.label()),
                "protocols": protocols_json,
                "listeners": planned,
                "audit": gw.audit,
                "audit_stats": audit_stats,
                "keys_total": gw.keys.len(),
                "keys_active": active_keys,
                "aliases_count": gw.aliases.len(),
                "providers_count": providers.len(),
                "models_count": model_count,
                "groups_count": group_count,
            }))?
        );
        return Ok(0);
    }

    println!(
        "{}",
        if gw.enabled {
            ::djg_l10n::t!("随应用启动：已开启")
        } else {
            ::djg_l10n::t!("随应用启动：已关闭")
        }
    );
    println!("{}", ::djg_l10n::t!("监听地址：{}", gw.effective_bind_addr()));
    for proto in GatewayProtocol::ALL {
        let ep = gw.protocols.get(proto);
        let state = if ep.enabled { ::djg_l10n::t!("启用") } else { ::djg_l10n::t!("停用") };
        println!("  {:<18} [{}]  {}", proto.label(), state, gw.protocol_local_url(proto));
    }
    println!(
        "{}",
        if gw.allow_lan {
            ::djg_l10n::t!("局域网访问：允许（远程请求必须使用网关密钥）")
        } else {
            ::djg_l10n::t!("局域网访问：仅本机")
        }
    );
    println!(
        "{}",
        if gw.require_auth_on_loopback {
            ::djg_l10n::t!("本机鉴权：必须携带网关密钥")
        } else {
            ::djg_l10n::t!("本机鉴权：免密")
        }
    );
    println!("{}", ::djg_l10n::t!("网关密钥：{active} 启用 / {total} 总计"; active: active_keys, total: gw.keys.len()));
    println!(
        "{}",
        ::djg_l10n::t!(
            "可转发资源：{providers} 个服务商 · {models} 个模型 · {groups} 个路由组";
            providers: providers.len(),
            models: model_count,
            groups: group_count
        )
    );
    println!(
        "{}",
        ::djg_l10n::t!(
            "审计存储：明细 {details} 条（{detail_bytes} 字节）· 统计桶 {buckets} 个（已压缩 {compacted} 条）";
            details: audit_stats.detail_entries,
            detail_bytes: audit_stats.detail_bytes,
            buckets: audit_stats.rollup_buckets,
            compacted: audit_stats.compacted_events_total
        )
    );
    Ok(0)
}

fn models(app: &App, as_json: bool) -> Result<i32> {
    let catalog = build_catalog(&app.harness, &app.config, &CallerAuth::Loopback { label: "cli".into() });
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&djg_plugins::gateway::protocol::catalog::openai_models_list(&catalog))?
        );
        return Ok(0);
    }
    if catalog.is_empty() {
        println!("{}", ::djg_l10n::t!("尚未配置任何可用模型。"));
        return Ok(0);
    }
    for m in &catalog {
        let kind = if m.is_group { ::djg_l10n::t!("路由组") } else { m.owned_by.as_str() };
        println!("{:<40} {}", m.id, kind);
    }
    Ok(0)
}

fn run_key(app: &App, action: KeyAction) -> Result<i32> {
    match action {
        KeyAction::List(args) => {
            let keys = app.config.get().gateway.keys.clone();
            if args.json {
                println!("{}", serde_json::to_string_pretty(&keys)?);
                return Ok(0);
            }
            if keys.is_empty() {
                println!("{}", ::djg_l10n::t!("尚未创建任何网关密钥。"));
                return Ok(0);
            }
            for k in &keys {
                let state = if k.enabled { ::djg_l10n::t!("启用") } else { ::djg_l10n::t!("停用") };
                let scope = if k.allowed_models.is_empty() {
                    ::djg_l10n::t!("全部模型").to_string()
                } else {
                    k.allowed_models.join(",")
                };
                println!("{}  {}  {}  [{}]  {}", k.id, k.name, k.key_prefix, state, scope);
            }
            Ok(0)
        }
        KeyAction::Add(args) => {
            let mut aliases = IndexMap::new();
            for raw in &args.aliases {
                let Some((from, to)) = raw.split_once('=') else {
                    bail!("{}", ::djg_l10n::t!("别名格式无效「{raw}」，应为 别名=目标模型。"; raw: raw));
                };
                let (from, to) = (from.trim(), to.trim());
                if from.is_empty() || to.is_empty() {
                    bail!("{}", ::djg_l10n::t!("别名和目标模型均不能为空：{raw}"; raw: raw));
                }
                aliases.insert(from.to_string(), to.to_string());
            }
            let expires_at_ms = args
                .expires_days
                .filter(|d| *d > 0)
                .map(|d| Utc::now().timestamp_millis().saturating_add(i64::from(d).saturating_mul(86_400_000)));
            let (entry, secret) = create_key_with_expiry(&app.config, args.name, args.models, aliases, expires_at_ms)
                .map_err(|e| anyhow::anyhow!(e))?;
            app.gateway.audit().record_key_lifecycle("created", &entry.id, &entry.name);
            if args.json {
                println!("{}", serde_json::to_string_pretty(&json!({ "entry": entry, "secret": secret }))?);
            } else {
                println!("{}", ::djg_l10n::t!("已创建网关密钥：{}（{}）", entry.name, entry.id));
                println!("{secret}");
                println!("{}", ::djg_l10n::t!("请立即妥善保存上述密钥，之后将无法再次查看完整内容。"));
            }
            Ok(0)
        }
        KeyAction::Revoke { id } => {
            if delete_key(&app.config, &id).map_err(|e| anyhow::anyhow!(e))? {
                app.gateway.audit().record_key_lifecycle("revoked", &id, &id);
                println!("{}", ::djg_l10n::t!("已吊销并删除密钥：{id}"; id: id));
                Ok(0)
            } else {
                bail!("{}", ::djg_l10n::t!("找不到密钥：{id}"; id: id));
            }
        }
        KeyAction::Enable { id } => {
            if set_key_enabled(&app.config, &id, true).map_err(|e| anyhow::anyhow!(e))? {
                app.gateway.audit().record_key_lifecycle("enabled", &id, &id);
                println!("{}", ::djg_l10n::t!("已启用密钥：{id}"; id: id));
                Ok(0)
            } else {
                bail!("{}", ::djg_l10n::t!("找不到密钥：{id}"; id: id));
            }
        }
        KeyAction::Disable { id } => {
            if set_key_enabled(&app.config, &id, false).map_err(|e| anyhow::anyhow!(e))? {
                app.gateway.audit().record_key_lifecycle("disabled", &id, &id);
                println!("{}", ::djg_l10n::t!("已停用密钥：{id}"; id: id));
                Ok(0)
            } else {
                bail!("{}", ::djg_l10n::t!("找不到密钥：{id}"; id: id));
            }
        }
    }
}

fn run_audit(app: &App, action: AuditAction) -> Result<i32> {
    let audit = app.gateway.audit();
    match action {
        AuditAction::Summary(args) => {
            let summary = audit.usage_summary(&GatewayUsageQuery {
                days: args.days,
                protocol: args.protocol,
                caller: args.caller,
                key_id: None,
                model: args.model,
            });
            if args.json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
                return Ok(0);
            }
            let t = summary.totals;
            println!(
                "{}",
                ::djg_l10n::t!(
                    "总请求：{req}（成功 {ok} / 失败 {fail} / 取消 {cancel}）· 鉴权拒绝 {auth} · 访问拒绝 {access}";
                    req: t.requests,
                    ok: t.success_requests,
                    fail: t.failed_requests,
                    cancel: t.cancelled_requests,
                    auth: t.auth_denied,
                    access: t.access_denied
                )
            );
            println!(
                "{}",
                ::djg_l10n::t!(
                    "Token：总计 {total}（输入 {inp} / 输出 {out} / 缓存读 {cr} / 思考 {rs}）· 平均延迟 {lat}ms";
                    total: t.total_tokens(),
                    inp: t.input_tokens,
                    out: t.output_tokens,
                    cr: t.cache_read_tokens,
                    rs: t.reasoning_tokens,
                    lat: t.avg_latency_ms
                )
            );
            if !summary.by_model.is_empty() {
                println!("\n{}", ::djg_l10n::t!("按模型："));
                for g in &summary.by_model {
                    println!("  {:<36} {} req  {} tok", g.key, g.totals.requests, g.totals.total_tokens());
                }
            }
            if !summary.by_protocol.is_empty() {
                println!("\n{}", ::djg_l10n::t!("按协议："));
                for g in &summary.by_protocol {
                    println!("  {:<18} {} req  {} tok", g.key, g.totals.requests, g.totals.total_tokens());
                }
            }
            if !summary.by_day.is_empty() {
                println!("\n{}", ::djg_l10n::t!("按日期："));
                for d in summary.by_day.iter().rev().take(14) {
                    println!("  {}  {} req  {} tok", d.day, d.totals.requests, d.totals.total_tokens());
                }
            }
            Ok(0)
        }
        AuditAction::List(args) => {
            let kind = match args.kind.as_deref() {
                Some(raw) => {
                    let Some(k) = GatewayAuditEventKind::parse(raw) else {
                        bail!("{}", ::djg_l10n::t!("不支持的审计事件类型：{raw}"; raw: raw));
                    };
                    Some(k)
                }
                None => None,
            };
            let events = audit.recent(args.limit, kind);
            if args.json {
                println!("{}", serde_json::to_string_pretty(&events)?);
                return Ok(0);
            }
            if events.is_empty() {
                println!("{}", ::djg_l10n::t!("暂无网关审计记录。"));
                return Ok(0);
            }
            for ev in events {
                println!(
                    "{}  {:>3}  {:<14}  {:<8}  {:<16}  {}  {} tok  {}ms",
                    ev.day_utc(),
                    ev.status,
                    ev.kind.as_str(),
                    ev.protocol,
                    ev.caller,
                    if ev.routed_model.is_empty() { &ev.path } else { &ev.routed_model },
                    ev.total_tokens(),
                    ev.latency_ms
                );
            }
            Ok(0)
        }
        AuditAction::Compact(args) => {
            let report = audit.maintain(args.all)?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "{}",
                    ::djg_l10n::t!(
                        "压缩完成：已压缩 {compacted} 条 · 清理噪声 {noise} 条 · 裁剪统计桶 {pruned} 个 · 保留明细 {kept} 条";
                        compacted: report.compacted_events,
                        noise: report.dropped_noise,
                        pruned: report.pruned_rollup_buckets,
                        kept: report.kept_detail_events
                    )
                );
            }
            Ok(0)
        }
        AuditAction::Stats(args) => {
            let policy = audit.policy();
            let stats = audit.storage_stats();
            if args.json {
                println!("{}", serde_json::to_string_pretty(&json!({ "policy": policy, "stats": stats }))?);
            } else {
                println!(
                    "{}",
                    ::djg_l10n::t!(
                        "审计明细：{details} 条（{detail_bytes} 字节）· 压缩统计：{buckets} 桶（{rollup_bytes} 字节）";
                        details: stats.detail_entries,
                        detail_bytes: stats.detail_bytes,
                        buckets: stats.rollup_buckets,
                        rollup_bytes: stats.rollup_bytes
                    )
                );
                println!(
                    "{}",
                    ::djg_l10n::t!(
                        "清理策略：每 {hours}h 检查 · 明细保留 {days} 天 / {max} 条 / {mb} MiB · 数值统计{keep}";
                        hours: policy.cleanup_interval_hours,
                        days: policy.detail_retention_days,
                        max: policy.max_detail_entries,
                        mb: policy.max_detail_storage_mb,
                        keep: if policy.keep_rollups_forever {
                            ::djg_l10n::t!("永久留存")
                        } else {
                            ::djg_l10n::t!("按天数清理")
                        }
                    )
                );
            }
            Ok(0)
        }
    }
}
