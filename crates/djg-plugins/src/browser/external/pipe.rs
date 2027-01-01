//! Chromium 的私有调试管道。只向本次创建的子进程写入固定命令，不监听网络端口。
use std::os::fd::OwnedFd;
use std::os::unix::{fs::DirBuilderExt, net::UnixStream};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use super::{allowed, disconnected};
use crate::browser::{identity, session_data::retired_marker};
use crate::config::ConfigStore;

fn executable(backend: &str) -> Option<&'static str> {
    let choices: &[&str] = match backend {
        "chrome" => &[
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/usr/bin/google-chrome-stable",
            "/usr/bin/google-chrome",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
        ],
        "edge" => &[
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/usr/bin/microsoft-edge-stable",
            "/usr/bin/microsoft-edge",
        ],
        _ => return None,
    };
    choices.iter().copied().find(|p| Path::new(p).is_file())
}

struct Profile {
    path: PathBuf,
    temporary: bool,
    retirement: PathBuf,
    _lease: std::fs::File,
}

impl Drop for Profile {
    fn drop(&mut self) {
        if self.temporary || self.retirement.exists() {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

pub(super) struct Pipe {
    requests: mpsc::Sender<Value>,
    responses: mpsc::Receiver<Value>,
    sequence: u64,
    task: tokio::task::JoinHandle<()>,
}

impl Pipe {
    pub async fn shutdown(self) {
        drop(self.requests);
        let _ = self.task.await;
    }

    pub fn closed(&self) -> bool {
        self.requests.is_closed()
    }

    pub fn start(config: Arc<ConfigStore>, session: &str, backend: &str, headless: bool) -> Result<Self, String> {
        let exe = executable(backend)
            .ok_or_else(|| ::djg_l10n::t!("未找到所选外部浏览器，请先安装 Chrome 或 Edge。").to_string())?;
        let failure = |_| ::djg_l10n::t!("无法启动独立浏览器，请检查安装和临时目录权限。").to_string();
        let dir = config.paths().browser_dir();
        let (persistent, lease) = identity::lock(&dir, session, backend)?;
        let retirement = retired_marker(&dir, session);
        if retirement.exists() {
            return Err(disconnected());
        }
        let temporary = !identity::enabled(&dir, session, backend)?;
        let path = if temporary {
            let path = std::env::temp_dir().join(format!("djg-browser-{}", uuid::Uuid::new_v4()));
            std::fs::DirBuilder::new().mode(0o700).create(&path).map_err(failure)?;
            path
        } else {
            persistent
        };
        let profile = Profile { path, temporary, retirement, _lease: lease };
        let (parent, child) = UnixStream::pair().map_err(failure)?;
        parent.set_nonblocking(true).map_err(failure)?;
        let socket = tokio::net::UnixStream::from_std(parent).map_err(failure)?;
        let mut command = tokio::process::Command::new(exe);
        command
            .args([
                "--remote-debugging-pipe",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-sync",
                "--disable-background-networking",
                "--disable-extensions",
                "--disable-component-update",
                "--disable-default-apps",
                "--disable-session-crashed-bubble",
                "--no-startup-window",
            ])
            .arg(format!("--user-data-dir={}", profile.path.display()))
            .stdin(Stdio::from(OwnedFd::from(child.try_clone().map_err(failure)?)))
            .stdout(Stdio::from(OwnedFd::from(child)))
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if headless {
            command.arg("--headless=new");
        }
        // SAFETY: 仅子进程执行，标准输入输出由上面构造。dup2 是异步信号安全函数，
        // 将私有流放在 Chromium 指定的 3、4 号描述符上，普通日志不能写入控制流。
        unsafe {
            command.pre_exec(|| {
                if libc::dup2(0, 3) < 0 || libc::dup2(1, 4) < 0 || libc::dup2(2, 0) < 0 || libc::dup2(2, 1) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().map_err(failure)?;
        let (requests, mut commands) = mpsc::channel::<Value>(4);
        let (replies, responses) = mpsc::channel(8);
        let task = tokio::spawn(async move {
            let (read, mut write) = socket.into_split();
            let mut reader = BufReader::new(read);
            let mut bytes = Vec::new();
            let idle = tokio::time::sleep(Duration::from_secs(1800));
            tokio::pin!(idle);
            let mut retirement_check = tokio::time::interval(Duration::from_millis(500));
            loop {
                // 取消调用时仍收完当前帧，晚到的应答由序号过滤，绝不重发。
                let mut bounded = (&mut reader).take((16 * 1024 * 1024 - bytes.len()) as u64);
                let packet = tokio::select! {
                    _ = &mut idle => break,
                    _ = retirement_check.tick() => {
                        if profile.retirement.exists() { break; }
                        continue;
                    }
                    command = commands.recv() => {
                        let Some(command) = command else {break};
                        idle.as_mut().reset(tokio::time::Instant::now()+Duration::from_secs(1800));
                        command
                    }
                    result = bounded.read_until(0, &mut bytes) => {
                        if !matches!(result,Ok(n) if n>0) || bytes.pop()!=Some(0) { break; }
                        let Ok(msg) = serde_json::from_slice::<Value>(&bytes) else { break };
                        bytes.clear();
                        if msg["method"] == "Fetch.requestPaused" {
                            let params = &msg["params"];
                            let url = params["request"]["url"].as_str().unwrap_or_default();
                            let id = &params["requestId"];
                            if allowed(url,&config) {
                                json!({"id":0,"sessionId":msg["sessionId"],"method":"Fetch.continueRequest","params":{"requestId":id}})
                            } else {
                                json!({"id":0,"sessionId":msg["sessionId"],"method":"Fetch.failRequest","params":{"requestId":id,"errorReason":"BlockedByClient"}})
                            }
                        } else {
                            if msg["id"].as_u64().is_some_and(|id| id!=0) && replies.try_send(msg).is_err() { break; }
                            continue;
                        }
                    }
                };
                if profile.retirement.exists() {
                    break;
                }
                let mut data = packet.to_string().into_bytes();
                data.push(0);
                if !matches!(tokio::time::timeout(Duration::from_secs(5), write.write_all(&data)).await, Ok(Ok(()))) {
                    break;
                }
            }
            // 空闲或正常退出时请求 Chromium 先刷新登录数据，再关闭管道。
            let close = b"{\"id\":0,\"method\":\"Browser.close\"}\0";
            let _ = tokio::time::timeout(Duration::from_secs(1), write.write_all(close)).await;
            let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
            drop(commands);
            drop(replies);
            drop(reader);
            drop(write);
            if !matches!(child.try_wait(), Ok(Some(_))) {
                let _ = child.kill().await;
            }
            let _ = tokio::task::spawn_blocking(move || drop(profile)).await;
        });
        Ok(Self { requests, responses, sequence: 0, task })
    }

    pub async fn call(&mut self, session: Option<&str>, method: &str, params: Value) -> Result<Value, String> {
        self.sequence += 1;
        let id = self.sequence;
        let mut packet = json!({"id":id,"method":method,"params":params});
        if let Some(session) = session {
            packet["sessionId"] = json!(session);
        }
        tokio::time::timeout(Duration::from_secs(12), async {
            self.requests.send(packet).await.map_err(|_| disconnected())?;
            while let Some(message) = self.responses.recv().await {
                if message["id"] == id {
                    if message.get("error").is_some() {
                        return Err(
                            ::djg_l10n::t!("外部浏览器未能完成操作，页面可能已经切换或关闭。请重新核对标签。").into()
                        );
                    }
                    return Ok(message["result"].clone());
                }
            }
            Err(disconnected())
        })
        .await
        .map_err(|_| disconnected())?
    }
}
