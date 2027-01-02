//! stdio 输入分帧、独立 writer 线程与请求调度循环。

use std::collections::VecDeque;
use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::Result;
use serde_json::Value;

use super::local::{LocalBackend, dispatch_bus_event};
use super::{MAX_LINE_BYTES, ServeBackend, ServerState, initialized_response, rpc_error};
use djg_protocol::ClientErrorCode;

/// 队列里允许积压的瞬态通知上限，超过后丢弃瞬态增量，绝不阻塞或挤掉控制响应与终态。
pub const MAX_TRANSIENT_QUEUED: usize = 512;

struct SinkItem {
    line: String,
    transient: bool,
}

struct SinkState {
    queue: VecDeque<SinkItem>,
    transient_count: usize,
    closed: bool,
    writer_gone: bool,
}

struct SinkShared {
    state: Mutex<SinkState>,
    cv: Condvar,
}

/// 轻量可克隆的发送端：只入队不做 IO，永不被慢 stdout 阻塞。
#[derive(Clone)]
pub struct SinkSender {
    shared: Arc<SinkShared>,
}

impl SinkSender {
    pub fn send_critical(&self, line: String) {
        let mut state = self.shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed || state.writer_gone {
            return;
        }
        state.queue.push_back(SinkItem { line, transient: false });
        drop(state);
        self.shared.cv.notify_one();
    }

    pub fn send_transient(&self, line: String) {
        let mut state = self.shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed || state.writer_gone || state.transient_count >= MAX_TRANSIENT_QUEUED {
            return;
        }
        state.transient_count += 1;
        state.queue.push_back(SinkItem { line, transient: true });
        drop(state);
        self.shared.cv.notify_one();
    }

    pub fn is_writer_gone(&self) -> bool {
        self.shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).writer_gone
    }
}

pub struct StdoutWriter {
    sender: SinkSender,
    join: Option<JoinHandle<()>>,
}

impl StdoutWriter {
    pub fn spawn_with<W: Write + Send + 'static>(mut writer: W) -> Self {
        let shared = Arc::new(SinkShared {
            state: Mutex::new(SinkState {
                queue: VecDeque::new(),
                transient_count: 0,
                closed: false,
                writer_gone: false,
            }),
            cv: Condvar::new(),
        });
        let thread_shared = Arc::clone(&shared);
        let join = std::thread::Builder::new()
            .name("djg-stdio-writer".into())
            .spawn(move || {
                loop {
                    let batch = {
                        let mut state = thread_shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        while state.queue.is_empty() && !state.closed && !state.writer_gone {
                            state = thread_shared.cv.wait(state).unwrap_or_else(std::sync::PoisonError::into_inner);
                        }
                        if state.queue.is_empty() && (state.closed || state.writer_gone) {
                            break;
                        }
                        let mut lines = Vec::new();
                        for _ in 0..128 {
                            let Some(item) = state.queue.pop_front() else { break };
                            if item.transient {
                                state.transient_count = state.transient_count.saturating_sub(1);
                            }
                            lines.push(item.line);
                        }
                        lines
                    };
                    let mut buf = Vec::new();
                    for line in &batch {
                        buf.extend_from_slice(line.as_bytes());
                        buf.push(b'\n');
                    }
                    if writer.write_all(&buf).is_err() || writer.flush().is_err() {
                        break;
                    }
                }
                {
                    let mut state = thread_shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    state.writer_gone = true;
                    state.queue.clear();
                    state.transient_count = 0;
                }
                thread_shared.cv.notify_all();
            })
            .expect("spawn stdio writer thread");
        Self { sender: SinkSender { shared }, join: Some(join) }
    }

    pub fn sender(&self) -> SinkSender {
        self.sender.clone()
    }

    pub fn is_writer_gone(&self) -> bool {
        self.sender.is_writer_gone()
    }

    pub fn close_and_join(mut self) {
        {
            let mut state = self.sender.shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            state.closed = true;
        }
        self.sender.shared.cv.notify_all();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for StdoutWriter {
    fn drop(&mut self) {
        {
            let mut state = self.sender.shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            state.closed = true;
        }
        self.sender.shared.cv.notify_all();
    }
}

// 先限制读取量，再丢弃超长帧的剩余部分。无换行输入也不会撑大缓冲。
pub fn read_frame(reader: &mut impl BufRead) -> std::io::Result<Option<Vec<u8>>> {
    let mut buf = Vec::new();
    let n = reader.take(MAX_LINE_BYTES as u64 + 2).read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
    } else if n > MAX_LINE_BYTES {
        reader.skip_until(b'\n')?;
    }
    Ok(Some(buf))
}

fn is_cancel_frame(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Value>(bytes)
        .ok()
        .and_then(|v| v.get("method").and_then(Value::as_str).map(str::to_owned))
        .is_some_and(|m| m == "run/cancel")
}

fn spawn_pump(
    rt: &tokio::runtime::Runtime,
    b: &LocalBackend,
    sink: SinkSender,
    frame_order: Arc<Mutex<()>>,
) -> tokio::task::JoinHandle<()> {
    let h = b.harness.clone();
    let store = b.store.clone();
    let subs = b.subscriptions.clone();
    let cfg = b.config.clone();
    let catalog = b.catalog.clone();
    let rx = h.bus().subscribe();
    rt.spawn(async move {
        while let Ok(item) = rx.next_item().await {
            let _order = frame_order.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let ev = match item {
                djg_core::BusStreamItem::Event(ev) => ev,
                djg_core::BusStreamItem::Gap(gap) => {
                    sink.send_critical(
                        serde_json::json!({
                            "jsonrpc": "2.0", "method": "event/gap", "params": {"skipped": gap.skipped}
                        })
                        .to_string(),
                    );
                    continue;
                }
            };
            let (critical, transient) = dispatch_bus_event(&h, &store, &subs, &cfg, &catalog, ev);
            for line in critical {
                sink.send_critical(line);
            }
            for line in transient {
                sink.send_transient(line);
            }
        }
    })
}

/// 独立写线程保证顺序与批量 flush；请求循环不直接碰 stdout，取消请求在批次内优先处理。
pub fn run_stdio(args: super::ServeArgs) -> Result<()> {
    let root: PathBuf = std::env::current_dir()?.canonicalize()?;
    let (tx, mut lines) = tokio::sync::mpsc::channel(32);
    std::thread::spawn(move || {
        let mut reader = std::io::stdin().lock();
        loop {
            match read_frame(&mut reader) {
                Ok(Some(buf)) => {
                    if tx.blocking_send(Ok(buf)).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = tx.blocking_send(Err(e));
                    break;
                }
            }
        }
    });
    let rt = tokio::runtime::Runtime::new()?;
    let writer = StdoutWriter::spawn_with(std::io::BufWriter::new(std::io::stdout()));
    let sender = writer.sender();
    // 订阅登记、应答与回放入队不可被实时推送穿插；总线接收和 stdout 写入仍独立。
    let frame_order = Arc::new(Mutex::new(()));
    let outcome: Result<()> = rt.block_on(async {
        let mut state = ServerState::new();
        let mut backend: Option<LocalBackend> = None;
        let mut pump: Option<tokio::task::JoinHandle<()>> = None;
        while !state.shutdown {
            let first = tokio::select! {
                res = lines.recv() => match res {
                    Some(Ok(bytes)) => bytes,
                    Some(Err(e)) => return Err(anyhow::Error::new(e)),
                    None => break,
                },
                _ = tokio::time::sleep(Duration::from_millis(200)) => {
                    if writer.is_writer_gone() {
                        break;
                    }
                    continue;
                }
            };
            let mut batch = vec![first];
            while batch.len() < 64 {
                match lines.try_recv() {
                    Ok(Ok(bytes)) => batch.push(bytes),
                    Ok(Err(e)) => return Err(anyhow::Error::new(e)),
                    Err(_) => break,
                }
            }
            if batch.len() > 1 {
                batch.sort_by_cached_key(|b| !is_cancel_frame(b));
            }
            for bytes in batch {
                if bytes.len() > MAX_LINE_BYTES {
                    sender.send_critical(rpc_error(
                        Value::Null,
                        -32600,
                        ClientErrorCode::InvalidRequest,
                        "message exceeds maximum line size",
                    ));
                    continue;
                }
                let Ok(line) = std::str::from_utf8(&bytes) else {
                    sender.send_critical(rpc_error(
                        Value::Null,
                        -32700,
                        ClientErrorCode::InvalidRequest,
                        "invalid utf-8",
                    ));
                    continue;
                };
                let _order = frame_order.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let (mut response, extra) =
                    state.handle_line_full(line, backend.as_mut().map(|b| b as &mut dyn ServeBackend));
                if backend.is_none() && state.initialized {
                    let id = serde_json::from_str::<Value>(line)
                        .ok()
                        .and_then(|v| v.get("id").cloned())
                        .unwrap_or(Value::Null);
                    match djg_plugins::boot::headless(djg_plugins::AppPaths::discover(), rt.handle().clone()) {
                        Ok(harness) => {
                            let capacity = std::env::var("DJG_SERVE_RESULT_CAPACITY")
                                .ok()
                                .and_then(|v| v.parse::<usize>().ok())
                                .unwrap_or(args.result_capacity);
                            let b = LocalBackend::new(root.clone(), harness, capacity);
                            pump = Some(spawn_pump(&rt, &b, sender.clone(), frame_order.clone()));
                            backend = Some(b);
                            response = Some(initialized_response(id, true));
                        }
                        Err(_) => {
                            state.initialized = false;
                            response = Some(rpc_error(id, -32010, ClientErrorCode::Internal, "cannot initialize host"));
                        }
                    }
                }
                if let Some(resp) = response {
                    sender.send_critical(resp);
                }
                for frame in extra {
                    sender.send_critical(frame);
                }
            }
        }
        if let Some(handle) = pump.take() {
            handle.abort();
        }
        if let Some(host) = backend.take() {
            host.harness.shutdown();
            let harness = host.harness.clone();
            drop(host);
            let _ = tokio::time::timeout(Duration::from_secs(3), async {
                for meta in harness.list_sessions() {
                    if let Ok(session) = harness.session(&meta.id) {
                        harness.agent(&session).wait_idle().await;
                    }
                }
            })
            .await;
        }
        Ok(())
    });
    writer.close_and_join();
    outcome
}
