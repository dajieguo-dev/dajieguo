//! 本机 socket 服务：一次处理一个连接，一行请求、一行响应。

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use djg_computer::proto::{
    DisplayInfo, Hello, PROTOCOL_VERSION, Permission, Request, Response, SOCKET_FILE, Status, TOKEN_FILE, code, method,
};
use serde_json::{Value, json};

use crate::actions::{self, State};
use crate::{apps, assist, display, peer, perms};

/// 请求的上限：一行 1 MiB 足够装下任何指令。
const MAX_REQUEST: u64 = 1 << 20;

static START: OnceLock<std::time::Instant> = OnceLock::new();
static LAST_ACTIVITY: AtomicU64 = AtomicU64::new(0);
static ACTIVE_CONNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// 进入关停流程后不再接受新连接，消除 watch 线程看到 active_conns == 0 与新连接接入之间的竞争窗口。
pub static SHUTTING_DOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn mono_secs() -> u64 {
    START.get_or_init(std::time::Instant::now).elapsed().as_secs()
}

pub fn touch() {
    LAST_ACTIVITY.store(mono_secs(), Ordering::Relaxed);
}

/// 距离上一次有人来调用过去了多少秒（单调时钟，不受系统校时或休眠跳变影响）。
pub fn idle_secs() -> u64 {
    mono_secs().saturating_sub(LAST_ACTIVITY.load(Ordering::Relaxed))
}

/// 当前正在处理的并发连接数。
pub fn active_conns() -> usize {
    ACTIVE_CONNS.load(Ordering::Acquire)
}

fn os_version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION.get_or_init(|| {
        std::process::Command::new("/usr/bin/sw_vers")
            .arg("-productVersion")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    })
}

pub fn status() -> Status {
    Status {
        protocol: PROTOCOL_VERSION,
        version: env!("CARGO_PKG_VERSION").to_string(),
        pid: std::process::id(),
        screen_recording: perms::screen_recording(),
        accessibility: perms::accessibility(),
        os_version: os_version().to_string(),
        displays: display::all()
            .into_iter()
            .map(|d| DisplayInfo {
                id: d.id,
                width: d.bounds.w.round() as u32,
                height: d.bounds.h.round() as u32,
                scale: d.scale,
                main: d.main,
            })
            .collect(),
        frontmost_app: apps::frontmost().map(|a| a.name),
    }
}

fn token_matches(dir: &Path, given: &str) -> bool {
    let Ok(expected) = std::fs::read_to_string(dir.join(TOKEN_FILE)) else { return false };
    let expected = expected.trim().as_bytes();
    let given = given.as_bytes();
    // 常数时间比较
    expected.len() == given.len()
        && !expected.is_empty()
        && expected.iter().zip(given).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0
}

pub fn cleanup(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(SOCKET_FILE));
}

const MAX_CONNS: usize = 16;

/// 阻塞地服务；只有出错才返回。
pub fn serve(dir: PathBuf, team: Option<String>) -> std::io::Result<()> {
    let path = dir.join(SOCKET_FILE);
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    touch();
    // 每个连接一个工作线程：耗时的 run 持有 state 的锁，hello / status / shutdown 不用锁，始终能及时响应
    let state = Arc::new(Mutex::new(State::default()));
    let dir = Arc::new(dir);
    let team = Arc::new(team);
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        if SHUTTING_DOWN.load(Ordering::SeqCst) {
            drop(stream);
            break;
        }
        touch();
        // 计数必须在 spawn 之前加，避免连接线程尚未被调度时 watch 误判 active_conns == 0。
        let prev = ACTIVE_CONNS.fetch_add(1, Ordering::AcqRel);
        if prev >= MAX_CONNS || SHUTTING_DOWN.load(Ordering::SeqCst) {
            ACTIVE_CONNS.fetch_sub(1, Ordering::AcqRel);
            if prev >= MAX_CONNS {
                crate::log("连接数已达上限，拒绝新连接");
            }
            drop(stream);
            if SHUTTING_DOWN.load(Ordering::SeqCst) {
                break;
            }
            continue;
        }
        let (state, dir, team) = (Arc::clone(&state), Arc::clone(&dir), Arc::clone(&team));
        let spawned = std::thread::Builder::new().name("djg-conn".into()).spawn(move || {
            struct ConnGuard;
            impl Drop for ConnGuard {
                fn drop(&mut self) {
                    ACTIVE_CONNS.fetch_sub(1, Ordering::AcqRel);
                    touch();
                }
            }
            let _guard = ConnGuard;
            objc2::rc::autoreleasepool(|_| {
                if let Err(e) = handle(stream, &state, &dir, team.as_deref()) {
                    crate::log(&format!("处理请求出错：{e}"));
                }
            });
        });
        if let Err(e) = spawned {
            ACTIVE_CONNS.fetch_sub(1, Ordering::AcqRel);
            crate::log(&format!("无法创建连接线程：{e}"));
        }
    }
    Ok(())
}

fn reply(stream: &mut UnixStream, resp: &Response) -> std::io::Result<()> {
    let mut line = serde_json::to_string(resp).map_err(std::io::Error::other)?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    stream.flush()
}

fn handle(mut stream: UnixStream, state: &Mutex<State>, dir: &Path, team: Option<&str>) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;

    if let Some(team) = team
        && !peer::peer_allowed(&stream, team)
    {
        crate::log("拒绝了一个未经签名校验的连接");
        return reply(
            &mut stream,
            &Response::failure(0, code::UNAUTHORIZED, ::djg_l10n::t!("调用方不是大结果的签名程序")),
        );
    }

    let mut line = String::new();
    let n = BufReader::new((&stream).take(MAX_REQUEST)).read_line(&mut line)?;
    if n == 0 {
        return Ok(());
    }
    if n as u64 >= MAX_REQUEST && !line.ends_with('\n') {
        return reply(&mut stream, &Response::failure(0, code::BAD_REQUEST, ::djg_l10n::t!("请求太大")));
    }
    let req: Request = match serde_json::from_str(line.trim()) {
        Ok(r) => r,
        Err(e) => {
            return reply(
                &mut stream,
                &Response::failure(0, code::BAD_REQUEST, ::djg_l10n::t!("请求格式不对：{e}"; e: e)),
            );
        }
    };
    if !token_matches(dir, &req.token) {
        return reply(&mut stream, &Response::failure(req.id, code::UNAUTHORIZED, ::djg_l10n::t!("令牌不对")));
    }

    let shutdown = req.method == method::SHUTDOWN;
    let resp = dispatch(state, &req);
    let result = reply(&mut stream, &resp);
    if shutdown {
        SHUTTING_DOWN.store(true, Ordering::SeqCst);
        crate::log("收到退出请求");
        // 等待当前正在执行的原子鼠标/键盘动作释放 state 锁后再退出，避免拖拽中途强杀导致按键卡死。
        let _drain = state.lock();
        cleanup(dir);
        std::process::exit(0);
    }
    result
}

fn dispatch(state: &Mutex<State>, req: &Request) -> Response {
    let id = req.id;
    match req.method.as_str() {
        method::HELLO => Response::success(
            id,
            json!(Hello {
                protocol: PROTOCOL_VERSION,
                version: env!("CARGO_PKG_VERSION").to_string(),
                pid: std::process::id()
            }),
        ),
        method::STATUS => Response::success(id, json!(status())),
        method::REQUEST_PERMISSION => {
            let permission = match req.params.get("permission").cloned().map(serde_json::from_value::<Permission>) {
                Some(Ok(p)) => p,
                _ => return Response::failure(id, code::BAD_REQUEST, ::djg_l10n::t!("缺少或不认识的 permission")),
            };
            let open_settings = req.params.get("open_settings").and_then(Value::as_bool).unwrap_or(false);
            perms::request(permission);
            if open_settings {
                // 系统授权框（如果这次会弹）先出来，没授权的话再把设置页带到前面
                std::thread::sleep(Duration::from_millis(700));
                let granted = match permission {
                    Permission::ScreenRecording => perms::screen_recording(),
                    Permission::Accessibility => perms::accessibility(),
                };
                if !granted {
                    perms::open_settings(permission);
                    // 在系统设置旁边浮一个小窗，里面的图标可以直接拖进列表，不用在列表里找
                    assist::show(permission);
                }
            }
            Response::success(id, json!(status()))
        }
        method::RUN => match actions::run(&mut state.lock().unwrap_or_else(|e| e.into_inner()), &req.params) {
            Ok(result) => Response::success(id, json!(result)),
            Err(e) => Response::failure(id, e.code, e.message),
        },
        method::SHUTDOWN => Response::success(id, json!({})),
        other => Response::failure(id, code::BAD_REQUEST, ::djg_l10n::t!("不认识的方法「{other}」"; other: other)),
    }
}
