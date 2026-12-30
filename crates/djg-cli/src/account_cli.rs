//! `djg auth` 与 `djg sync`：账号登录、设备与端到端同步命令行入口（与桌面端共用 `djg_plugins::sync`）。

use std::io::IsTerminal;

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use djg_plugins::App;
use djg_plugins::sync::{PairChoice, SyncRunState};
use tokio::task::JoinHandle;

#[derive(Args)]
pub struct AuthArgs {
    #[command(subcommand)]
    pub action: AuthAction,
}

#[derive(Subcommand)]
pub enum AuthAction {
    #[command(about = ::djg_l10n::t!("登录账号（打开系统浏览器 PKCE 授权，或用 --code / 交互输入粘贴 8 位授权码）"))]
    Login(LoginArgs),
    #[command(about = ::djg_l10n::t!("查看当前账号登录状态"))]
    Status,
    #[command(about = ::djg_l10n::t!("退出登录（保留本机所有配置与密钥）"))]
    Logout,
}

#[derive(Args)]
pub struct LoginArgs {
    #[arg(help = ::djg_l10n::t!("直接指定 8 位授权码（脚本或非交互环境用；也可设环境变量 DAJIEGUO_LOGIN_CODE）"))]
    #[arg(long)]
    pub code: Option<String>,
}

#[derive(Args)]
pub struct SyncArgs {
    #[command(subcommand)]
    pub action: SyncAction,
}

#[derive(Subcommand)]
pub enum SyncAction {
    #[command(about = ::djg_l10n::t!("立即与云端同步一次（手动执行不受「禁止后台自动联网」限制）"))]
    Now,
    #[command(about = ::djg_l10n::t!("首次配对或重新选择合并方向"))]
    Pair(PairArgs),
    #[command(about = ::djg_l10n::t!("显示同步状态"))]
    Status(StatusArgs),
    #[command(about = ::djg_l10n::t!("开启或关闭端到端加密的 API Key 同步"))]
    Secrets(SecretsArgs),
}

#[derive(Args)]
pub struct PairArgs {
    #[arg(help = ::djg_l10n::t!("合并方向：merge-local（同名冲突保留本机）| merge-cloud（同名用云端）| push-local（本机自定义项覆盖云端同名）"))]
    #[arg(long, default_value = "merge-local")]
    pub mode: String,
}

#[derive(Args)]
pub struct StatusArgs {
    #[arg(help = ::djg_l10n::t!("以 JSON 输出"))]
    #[arg(long)]
    pub json: bool,
}

#[derive(Args)]
pub struct SecretsArgs {
    #[arg(help = ::djg_l10n::t!("关闭端到端密钥同步（不再上传/下载密钥）"))]
    #[arg(long)]
    pub disable: bool,
    #[arg(help = ::djg_l10n::t!("端到端同步口令（注意命令行参数会留在 shell 历史；更推荐环境变量 DAJIEGUO_SYNC_PASSPHRASE、管道或交互隐藏输入）"))]
    #[arg(long)]
    pub passphrase: Option<String>,
}

async fn await_join<T>(h: JoinHandle<Result<T, String>>) -> Result<T> {
    h.await.map_err(|e| anyhow::anyhow!(e.to_string()))?.map_err(|e| anyhow::anyhow!(e))
}

pub async fn run_auth(app: &App, action: AuthAction) -> Result<i32> {
    match action {
        AuthAction::Login(args) => {
            let code = args
                .code
                .or_else(|| std::env::var("DAJIEGUO_LOGIN_CODE").ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let profile = if let Some(code) = code {
                await_join(app.sync.login_with_code(code)).await?
            } else {
                login_interactive(app).await?
            };
            println!("{}", ::djg_l10n::t!("已登录账号：{}", profile.label));
            println!("{}", ::djg_l10n::t!("服务地址：{}", app.sync.auth().base_url()));
            Ok(0)
        }
        AuthAction::Status => {
            let st = app.sync.status();
            if !st.logged_in {
                println!("{}", ::djg_l10n::t!("当前未登录账号（不登录也可正常使用大结果）。"));
                return Ok(0);
            }
            match app.sync.auth().fetch_profile().await {
                Ok(p) => {
                    println!("{}", ::djg_l10n::t!("已登录账号：{}", p.label));
                    println!("{}", ::djg_l10n::t!("服务地址：{}", app.sync.auth().base_url()));
                }
                Err(e) => {
                    println!("{}", ::djg_l10n::t!("本地有登录凭据，但验证失败：{e}"; e: e.to_string()));
                    return Ok(1);
                }
            }
            Ok(0)
        }
        AuthAction::Logout => {
            let _ = app.sync.logout().await;
            println!("{}", ::djg_l10n::t!("已退出登录，本机配置与 API Key 保持不变。"));
            Ok(0)
        }
    }
}

async fn login_interactive(app: &App) -> Result<djg_plugins::sync::AccountProfile> {
    let (url, mut inner) = await_join(app.sync.prepare_browser_login()).await?;
    println!("{}", ::djg_l10n::t!("请在浏览器中完成授权："));
    println!("{url}");
    open_system_browser(&url);
    if std::io::stdin().is_terminal() {
        println!("{}", ::djg_l10n::t!("若按钮未自动唤起应用，也可在这里直接粘贴网页上显示的 8 位授权码后回车："));
        let mut input = tokio::task::spawn_blocking(|| {
            let mut buf = String::new();
            std::io::stdin().read_line(&mut buf).ok().map(|_| buf)
        });
        tokio::select! {
            joined = &mut inner => {
                input.abort();
                return joined.map_err(|e| anyhow::anyhow!(e.to_string()))?.map_err(|e| anyhow::anyhow!(e));
            }
            got = &mut input => {
                let typed = got.ok().flatten().unwrap_or_default();
                let typed = typed.trim();
                if !typed.is_empty() {
                    return app
                        .sync
                        .login_with_code(typed.to_string())
                        .await
                        .map_err(|e| anyhow::anyhow!(e.to_string()))?
                        .map_err(|e| anyhow::anyhow!(e));
                }
            }
        }
    }
    inner.await.map_err(|e| anyhow::anyhow!(e.to_string()))?.map_err(|e| anyhow::anyhow!(e))
}

pub async fn run_sync(app: &App, action: SyncAction) -> Result<i32> {
    match action {
        SyncAction::Now => {
            let msg = await_join(app.sync.sync_now()).await?;
            println!("{msg}");
            Ok(if app.sync.state_snapshot().last_error.is_some() { 1 } else { 0 })
        }
        SyncAction::Pair(args) => {
            let choice = match args.mode.as_str() {
                "merge-local" => PairChoice::MergeLocalWins,
                "merge-cloud" => PairChoice::MergeCloudWins,
                "push-local" => PairChoice::PushLocalCustomized,
                _ => bail!("{}", ::djg_l10n::t!("未知配对模式：{}", args.mode)),
            };
            let msg = await_join(app.sync.pair(choice)).await?;
            println!("{msg}");
            Ok(if app.sync.state_snapshot().last_error.is_some() { 1 } else { 0 })
        }
        SyncAction::Status(args) => {
            let s = app.sync.status();
            let state_name = match s.run_state {
                SyncRunState::Idle => "idle",
                SyncRunState::Syncing => "syncing",
                SyncRunState::Paused => "paused",
                SyncRunState::NeedsPairing => "needs_pairing",
                SyncRunState::SignedOut => "signed_out",
                SyncRunState::Error => "error",
            };
            if args.json {
                let val = serde_json::json!({
                    "logged_in": s.logged_in,
                    "account_id": s.account_id,
                    "account_label": s.account_label,
                    "state": state_name,
                    "paired": s.paired,
                    "categories": s.categories,
                    "e2ee_unlocked": s.e2ee_unlocked,
                    "last_sync_ms": s.last_sync_ms,
                    "last_error": s.last_error,
                    "last_note": s.last_note,
                    "server": app.sync.auth().base_url(),
                });
                println!("{}", serde_json::to_string_pretty(&val)?);
            } else {
                let login_label = if s.logged_in { ::djg_l10n::t!("已登录") } else { ::djg_l10n::t!("未登录") };
                println!("{}", ::djg_l10n::t!("登录状态：{}", login_label));
                if let Some(id) = &s.account_id {
                    println!("{}", ::djg_l10n::t!("账号：{}（{}）", s.account_label, id));
                }
                println!("{}", ::djg_l10n::t!("状态：{} · 已完成首次配对：{}", state_name, s.paired));
                println!(
                    "{}",
                    ::djg_l10n::t!(
                        "同步类别：models={} agent={} files={} secrets={}",
                        s.categories.models,
                        s.categories.agent,
                        s.categories.files,
                        s.categories.secrets
                    )
                );
                if let Some(err) = s.last_error {
                    println!("{}", ::djg_l10n::t!("最近错误：{err}"; err: err));
                }
                if let Some(note) = s.last_note {
                    println!("{note}");
                }
            }
            Ok(0)
        }
        SyncAction::Secrets(args) => {
            if args.disable {
                await_join(app.sync.disable_secret_sync()).await?;
                println!("{}", ::djg_l10n::t!("已关闭端到端密钥同步（本地密钥保持不变）。"));
                return Ok(0);
            }
            let pass = match args.passphrase.or_else(|| std::env::var("DAJIEGUO_SYNC_PASSPHRASE").ok()) {
                Some(p) => p,
                None if !std::io::stdin().is_terminal() => {
                    let mut line = String::new();
                    std::io::BufRead::read_line(&mut std::io::stdin().lock(), &mut line)?;
                    let line = line.trim_end_matches(['\r', '\n']).to_string();
                    if line.is_empty() {
                        bail!(
                            "{}",
                            ::djg_l10n::t!(
                                "请通过 --passphrase、环境变量 DAJIEGUO_SYNC_PASSPHRASE 或标准输入提供同步口令"
                            )
                        );
                    }
                    line
                }
                None => read_passphrase_interactive()?,
            };
            await_join(app.sync.enable_secret_sync(pass)).await?;
            println!("{}", ::djg_l10n::t!("端到端密钥同步已开启（密钥在离开本机前已加密，服务端无法读取明文）。"));
            if app.sync.state_snapshot().paired {
                let msg = await_join(app.sync.sync_now()).await?;
                println!("{msg}");
                Ok(if app.sync.state_snapshot().last_error.is_some() { 1 } else { 0 })
            } else {
                Ok(0)
            }
        }
    }
}

fn read_passphrase_interactive() -> Result<String> {
    #[cfg(unix)]
    {
        use std::process::{Command, Stdio};
        struct EchoGuard(std::fs::File);
        impl Drop for EchoGuard {
            fn drop(&mut self) {
                if let Ok(f) = self.0.try_clone() {
                    let _ = Command::new("stty").arg("echo").stdin(Stdio::from(f)).status();
                }
            }
        }
        let tty = std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty")?;
        let ok = Command::new("stty").arg("-echo").stdin(Stdio::from(tty.try_clone()?)).status()?;
        if !ok.success() {
            bail!("{}", ::djg_l10n::t!("无法关闭终端回显，请改用环境变量或管道提供同步口令"));
        }
        let guard = EchoGuard(tty.try_clone()?);
        eprint!("{}", ::djg_l10n::t!("请输入同步口令（输入不回显，至少 8 个字符）："));
        use std::io::Write;
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(tty.try_clone()?), &mut line)?;
        drop(guard);
        eprintln!();
        let line = line.trim_end_matches(['\r', '\n']).to_string();
        if line.is_empty() {
            bail!("{}", ::djg_l10n::t!("同步口令不能为空"));
        }
        Ok(line)
    }
    #[cfg(not(unix))]
    {
        eprint!("{}", ::djg_l10n::t!("请输入同步口令（至少 8 个字符）："));
        use std::io::Write;
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        std::io::BufRead::read_line(&mut std::io::stdin().lock(), &mut line)?;
        let line = line.trim_end_matches(['\r', '\n']).to_string();
        if line.is_empty() {
            bail!("{}", ::djg_l10n::t!("同步口令不能为空"));
        }
        Ok(line)
    }
}

fn open_system_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let res = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let res = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let res = std::process::Command::new("xdg-open").arg(url).spawn();
    let _ = res;
}

#[cfg(test)]
mod account_cli_clap_tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct AuthCli {
        #[command(flatten)]
        args: AuthArgs,
    }

    #[derive(Parser)]
    struct SyncCli {
        #[command(flatten)]
        args: SyncArgs,
    }

    #[test]
    fn auth_login_code_status_logout_clap_解析() {
        let cli = AuthCli::try_parse_from(["djg", "login"]).unwrap();
        let AuthAction::Login(login) = cli.args.action else { panic!("应为 login 子命令") };
        assert_eq!(login.code, None);

        let cli = AuthCli::try_parse_from(["djg", "login", "--code", " 12345678 "]).unwrap();
        let AuthAction::Login(login) = cli.args.action else { panic!("应为 login 子命令") };
        assert_eq!(login.code.as_deref(), Some(" 12345678 "));

        assert!(matches!(AuthCli::try_parse_from(["djg", "status"]).unwrap().args.action, AuthAction::Status));
        assert!(matches!(AuthCli::try_parse_from(["djg", "logout"]).unwrap().args.action, AuthAction::Logout));

        assert!(AuthCli::try_parse_from(["djg"]).is_err());
        assert!(AuthCli::try_parse_from(["djg", "login", "--code"]).is_err());
        assert!(AuthCli::try_parse_from(["djg", "login", "12345678"]).is_err());
    }

    #[test]
    fn sync_子命令默认值与标志位_clap_解析() {
        let cli = SyncCli::try_parse_from(["djg", "pair"]).unwrap();
        let SyncAction::Pair(pair) = cli.args.action else { panic!("应为 pair 子命令") };
        assert_eq!(pair.mode, "merge-local");

        let cli = SyncCli::try_parse_from(["djg", "pair", "--mode", "push-local"]).unwrap();
        let SyncAction::Pair(pair) = cli.args.action else { panic!("应为 pair 子命令") };
        assert_eq!(pair.mode, "push-local");

        let cli = SyncCli::try_parse_from(["djg", "status", "--json"]).unwrap();
        let SyncAction::Status(st) = cli.args.action else { panic!("应为 status 子命令") };
        assert!(st.json);

        let cli = SyncCli::try_parse_from(["djg", "secrets", "--disable", "--passphrase", "pw"]).unwrap();
        let SyncAction::Secrets(sec) = cli.args.action else { panic!("应为 secrets 子命令") };
        assert!(sec.disable);
        assert_eq!(sec.passphrase.as_deref(), Some("pw"));

        let cli = SyncCli::try_parse_from(["djg", "now"]).unwrap();
        assert!(matches!(cli.args.action, SyncAction::Now));

        assert!(SyncCli::try_parse_from(["djg"]).is_err());
        assert!(SyncCli::try_parse_from(["djg", "status", "--extra"]).is_err());
    }
}
