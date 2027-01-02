//! stdio 输入分帧、双车道有界 writer 线程与请求调度循环。
//!
//! 控制车道（RPC 应答、`run/finished`、终态 result、审批请求、合并后的 `event/gap`）优先于事件车道写出，
//! 因此慢消费者积压事件不会饿死终态查询；事件车道同时受字节数与条数上限约束。

use std::collections::{HashMap, VecDeque, hash_map::Entry};
use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::Result;
use djg_protocol::WireRevision;
pub use djg_protocol::client::MAX_TRANSIENT_QUEUED;
use djg_protocol::client::StdioQueueLimits;
use serde_json::Value;

use super::local::{LocalBackend, dispatch_bus_event};
use super::{MAX_LINE_BYTES, ServeBackend, ServerState, initialized_response_with_limits, rpc_error};
use djg_protocol::ClientErrorCode;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum GapKind {
    Committed,
    Transient,
    Bus,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct GapKey {
    kind: GapKind,
    sub_id: Option<String>,
    session_id: Option<String>,
}

struct PendingGap {
    skipped: u64,
    from_seq: Option<u64>,
    to_seq: Option<u64>,
    reason: &'static str,
}

enum ControlItem {
    Line(String),
    Gap(GapKey),
}

struct EventItem {
    line: String,
    transient: bool,
}

struct SinkState {
    control: VecDeque<ControlItem>,
    control_bytes: usize,
    events: VecDeque<EventItem>,
    event_bytes: usize,
    transient_count: usize,
    gaps: HashMap<GapKey, PendingGap>,
    closed: bool,
    writer_gone: bool,
}

struct SinkShared {
    state: Mutex<SinkState>,
    cv: Condvar,
}

fn record_gap(
    state: &mut SinkState,
    key: GapKey,
    skipped: u64,
    from_seq: Option<u64>,
    to_seq: Option<u64>,
    reason: &'static str,
) {
    match state.gaps.entry(key.clone()) {
        Entry::Vacant(slot) => {
            slot.insert(PendingGap { skipped, from_seq, to_seq, reason });
            state.control.push_back(ControlItem::Gap(key));
        }
        Entry::Occupied(mut slot) => {
            let gap = slot.get_mut();
            gap.skipped = gap.skipped.saturating_add(skipped);
            if let Some(from) = from_seq {
                gap.from_seq = Some(gap.from_seq.map_or(from, |cur| cur.min(from)));
            }
            if let Some(to) = to_seq {
                gap.to_seq = Some(gap.to_seq.map_or(to, |cur| cur.max(to)));
            }
        }
    }
}

fn gap_line(key: &GapKey, gap: &PendingGap) -> String {
    let mut params = serde_json::Map::new();
    params.insert("skipped".into(), serde_json::json!(gap.skipped));
    params.insert("reason".into(), serde_json::json!(gap.reason));
    if let Some(from) = gap.from_seq {
        params.insert("from_seq".into(), serde_json::json!(WireRevision(from)));
        params.insert("after_seq".into(), serde_json::json!(WireRevision(from.saturating_sub(1))));
    }
    if let Some(to) = gap.to_seq {
        params.insert("to_seq".into(), serde_json::json!(WireRevision(to)));
    }
    if let Some(sid) = &key.session_id {
        params.insert("session_id".into(), serde_json::json!(sid));
    }
    if let Some(sub) = &key.sub_id {
        params.insert("subscription_id".into(), serde_json::json!(sub));
    }
    serde_json::json!({"jsonrpc":"2.0","method":"event/gap","params":Value::Object(params)}).to_string()
}

/// 只在丢弃路径解析一次帧元数据，正常入队零 JSON 解析开销。
fn line_meta(line: &str) -> (Option<String>, Option<String>, Option<u64>) {
    let Ok(value) = serde_json::from_str::<Value>(line) else { return (None, None, None) };
    let params = value.get("params");
    let sub_id = params.and_then(|p| p.get("subscription_id")).and_then(Value::as_str).map(str::to_owned);
    let session_id = params.and_then(|p| p.get("session_id")).and_then(Value::as_str).map(str::to_owned);
    let seq = params.and_then(|p| p.get("seq")).and_then(Value::as_str).and_then(|s| s.parse::<u64>().ok());
    (sub_id, session_id, seq)
}

/// 轻量可克隆的发送端：只入队不做 IO，永不被慢 stdout 阻塞。
#[derive(Clone)]
pub struct SinkSender {
    shared: Arc<SinkShared>,
    limits: StdioQueueLimits,
}

impl SinkSender {
    /// 控制车道入队：请求响应、终态广播等绝不因事件车道满而被丢弃。
    pub fn send_critical(&self, line: String) {
        let size = line.len() + 1;
        let mut state = self.shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed || state.writer_gone {
            return;
        }
        if state.control.len() >= self.limits.max_control_queue_items
            || state.control_bytes.saturating_add(size) > self.limits.max_control_queue_bytes
        {
            // 控制车道自身被灌满（如对端完全停止读取且大量连发请求）时主动断开，不无限涨内存。
            state.closed = true;
            drop(state);
            self.shared.cv.notify_all();
            return;
        }
        state.control_bytes += size;
        state.control.push_back(ControlItem::Line(line));
        drop(state);
        self.shared.cv.notify_one();
    }

    pub fn send_transient(&self, line: String) {
        let size = line.len() + 1;
        let mut state = self.shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed || state.writer_gone {
            return;
        }
        let full = state.transient_count >= self.limits.max_transient_queued
            || state.events.len() >= self.limits.max_event_queue_items
            || state.event_bytes.saturating_add(size) > self.limits.max_event_queue_bytes;
        if full {
            let (sub_id, session_id, _) = line_meta(&line);
            let key = GapKey { kind: GapKind::Transient, sub_id, session_id };
            record_gap(&mut state, key, 1, None, None, "transient_overflow");
            drop(state);
            self.shared.cv.notify_one();
            return;
        }
        state.event_bytes += size;
        state.transient_count += 1;
        state.events.push_back(EventItem { line, transient: true });
        drop(state);
        self.shared.cv.notify_one();
    }

    /// 持久事件入队：优先腾退队列里的瞬态帧；仍超出事件预算时丢弃并入队显式 `event/gap` 走控制车道。
    pub fn send_committed(&self, line: String) {
        let size = line.len() + 1;
        let mut state = self.shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed || state.writer_gone {
            return;
        }
        let over = |s: &SinkState| {
            !s.events.is_empty()
                && (s.event_bytes.saturating_add(size) > self.limits.max_event_queue_bytes
                    || s.events.len() >= self.limits.max_event_queue_items)
        };
        while over(&state) {
            let Some(pos) = state.events.iter().position(|item| item.transient) else { break };
            if let Some(removed) = state.events.remove(pos) {
                state.event_bytes = state.event_bytes.saturating_sub(removed.line.len() + 1);
                state.transient_count = state.transient_count.saturating_sub(1);
                let (sub_id, session_id, _) = line_meta(&removed.line);
                let key = GapKey { kind: GapKind::Transient, sub_id, session_id };
                record_gap(&mut state, key, 1, None, None, "transient_evicted");
            }
        }
        if over(&state) {
            let (sub_id, session_id, seq) = line_meta(&line);
            let key = GapKey { kind: GapKind::Committed, sub_id, session_id };
            record_gap(&mut state, key, 1, seq, seq, "slow_consumer");
            drop(state);
            self.shared.cv.notify_one();
            return;
        }
        state.event_bytes += size;
        state.events.push_back(EventItem { line, transient: false });
        drop(state);
        self.shared.cv.notify_one();
    }

    pub fn send_bus_gap(&self, skipped: u64, from_seq: Option<u64>, to_seq: Option<u64>) {
        let mut state = self.shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed || state.writer_gone {
            return;
        }
        let key = GapKey { kind: GapKind::Bus, sub_id: None, session_id: None };
        record_gap(&mut state, key, skipped, from_seq, to_seq, "bus_overflow");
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
    #[cfg(test)]
    pub fn spawn_with(writer: impl Write + Send + 'static) -> Self {
        Self::spawn_with_limits(writer, StdioQueueLimits::default())
    }

    pub fn spawn_with_limits<W: Write + Send + 'static>(mut writer: W, limits: StdioQueueLimits) -> Self {
        let shared = Arc::new(SinkShared {
            state: Mutex::new(SinkState {
                control: VecDeque::new(),
                control_bytes: 0,
                events: VecDeque::new(),
                event_bytes: 0,
                transient_count: 0,
                gaps: HashMap::new(),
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
                    let batch: Vec<String> = {
                        let mut state = thread_shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        while state.control.is_empty() && state.events.is_empty() && !state.closed && !state.writer_gone
                        {
                            state = thread_shared.cv.wait(state).unwrap_or_else(std::sync::PoisonError::into_inner);
                        }
                        if state.control.is_empty() && state.events.is_empty() && (state.closed || state.writer_gone) {
                            break;
                        }
                        let mut lines = Vec::new();
                        while lines.len() < 128 {
                            if let Some(item) = state.control.pop_front() {
                                match item {
                                    ControlItem::Line(line) => {
                                        state.control_bytes = state.control_bytes.saturating_sub(line.len() + 1);
                                        lines.push(line);
                                    }
                                    ControlItem::Gap(key) => {
                                        if let Some(gap) = state.gaps.remove(&key) {
                                            lines.push(gap_line(&key, &gap));
                                        }
                                    }
                                }
                                continue;
                            }
                            let Some(item) = state.events.pop_front() else { break };
                            state.event_bytes = state.event_bytes.saturating_sub(item.line.len() + 1);
                            if item.transient {
                                state.transient_count = state.transient_count.saturating_sub(1);
                            }
                            lines.push(item.line);
                        }
                        lines
                    };
                    if batch.is_empty() {
                        continue;
                    }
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
                    state.control.clear();
                    state.events.clear();
                    state.gaps.clear();
                    state.control_bytes = 0;
                    state.event_bytes = 0;
                    state.transient_count = 0;
                }
                thread_shared.cv.notify_all();
            })
            .expect("spawn stdio writer thread");
        Self { sender: SinkSender { shared, limits }, join: Some(join) }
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
                    sink.send_bus_gap(gap.skipped, gap.from_seq, gap.to_seq);
                    continue;
                }
            };
            let (control, committed, transient) = dispatch_bus_event(&h, &store, &subs, &cfg, &catalog, ev);
            for line in control {
                sink.send_critical(line);
            }
            for line in committed {
                sink.send_committed(line);
            }
            for line in transient {
                sink.send_transient(line);
            }
        }
    })
}

fn env_usize(name: &str, fallback: usize, min: usize) -> usize {
    std::env::var(name).ok().and_then(|v| v.parse::<usize>().ok()).map_or(fallback, |n| n.max(min))
}

/// 独立写线程保证顺序与批量 flush；请求循环不直接碰 stdout，取消请求在批次内优先处理。
pub fn run_stdio(args: super::ServeArgs) -> Result<()> {
    let root: PathBuf = std::env::current_dir()?.canonicalize()?;
    let limits = StdioQueueLimits {
        max_event_queue_bytes: env_usize("DJG_SERVE_MAX_EVENT_QUEUE_BYTES", args.event_queue_max_bytes, 256),
        max_event_queue_items: env_usize("DJG_SERVE_MAX_EVENT_QUEUE_ITEMS", args.event_queue_max_items, 1),
        max_transient_queued: env_usize("DJG_SERVE_MAX_TRANSIENT_QUEUED", MAX_TRANSIENT_QUEUED, 1),
        ..StdioQueueLimits::default()
    };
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
    let rt_handle = rt.handle().clone();
    let writer = StdoutWriter::spawn_with_limits(std::io::BufWriter::new(std::io::stdout()), limits);
    let sender = writer.sender();
    // 订阅登记、应答与回放入队不可被实时推送穿插；总线接收和 stdout 写入仍独立。
    let frame_order = Arc::new(Mutex::new(()));
    let outcome: Result<()> = rt.block_on(async {
        let mut state = ServerState::new();
        state.set_queue_limits(limits);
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
                let (mut response, extra) = {
                    let _order = frame_order.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    state.handle_line_full(line, backend.as_mut().map(|b| b as &mut dyn ServeBackend))
                };
                if backend.is_none() && state.initialized {
                    let id = serde_json::from_str::<Value>(line)
                        .ok()
                        .and_then(|v| v.get("id").cloned())
                        .unwrap_or(Value::Null);
                    // 首次握手把磁盘/配置初始化放到 blocking 线程池，避免占住 tokio 工作线程。
                    let paths = djg_plugins::AppPaths::discover();
                    let boot_handle = rt_handle.clone();
                    let booted =
                        tokio::task::spawn_blocking(move || djg_plugins::boot::headless(paths, boot_handle)).await;
                    match booted {
                        Ok(Ok(harness)) => {
                            let capacity = std::env::var("DJG_SERVE_RESULT_CAPACITY")
                                .ok()
                                .and_then(|v| v.parse::<usize>().ok())
                                .unwrap_or(args.result_capacity);
                            let b = LocalBackend::new(root.clone(), harness, capacity);
                            pump = Some(spawn_pump(&rt, &b, sender.clone(), frame_order.clone()));
                            backend = Some(b);
                            response = Some(initialized_response_with_limits(id, true, limits));
                        }
                        _ => {
                            state.initialized = false;
                            response = Some(rpc_error(id, -32010, ClientErrorCode::Internal, "cannot initialize host"));
                        }
                    }
                }
                {
                    let _order = frame_order.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(resp) = response {
                        sender.send_critical(resp);
                    }
                    for frame in extra {
                        sender.send_committed(frame);
                    }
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
                    if harness.run_snapshot(&meta.id).is_some()
                        && let Ok(session) = harness.session(&meta.id)
                    {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    struct GateWriter {
        open: Arc<AtomicBool>,
        lines: Arc<Mutex<Vec<String>>>,
        partial: Vec<u8>,
    }

    impl Write for GateWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            while !self.open.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(2));
            }
            for b in buf {
                if *b == b'\n' {
                    self.lines.lock().unwrap().push(String::from_utf8(self.partial.clone()).unwrap());
                    self.partial.clear();
                } else {
                    self.partial.push(*b);
                }
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl SinkSender {
        fn queue_snapshot(&self) -> (usize, usize, usize, usize) {
            let s = self.shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            (s.control.len(), s.events.len(), s.event_bytes, s.transient_count)
        }
    }

    #[test]
    fn event_queue_dual_limits_and_explicit_gap_with_live_control_lane() {
        // 分别验证「条数上限为主」与「字节上限为主」两种配置。
        for limits in [
            StdioQueueLimits {
                max_event_queue_bytes: 256 * 1024,
                max_event_queue_items: 32,
                max_transient_queued: 8,
                max_control_queue_bytes: 8 * 1024 * 1024,
                max_control_queue_items: 4096,
            },
            StdioQueueLimits {
                max_event_queue_bytes: 16 * 1024,
                max_event_queue_items: 10_000,
                max_transient_queued: 10_000,
                max_control_queue_bytes: 8 * 1024 * 1024,
                max_control_queue_items: 4096,
            },
        ] {
            let open = Arc::new(AtomicBool::new(false));
            let lines = Arc::new(Mutex::new(Vec::new()));
            let writer = StdoutWriter::spawn_with_limits(
                GateWriter { open: open.clone(), lines: lines.clone(), partial: Vec::new() },
                limits,
            );
            let sender = writer.sender();
            let total = 5_000_u64;
            let t0 = Instant::now();
            for i in 0..20_000 {
                sender.send_transient(format!("transient-{i}-payload-payload-payload"));
            }
            assert!(t0.elapsed() < Duration::from_secs(2), "transient enqueue blocked");
            let t1 = Instant::now();
            for i in 1..=total {
                let frame = serde_json::json!({
                    "jsonrpc": "2.0", "method": "session/event",
                    "params": {
                        "event": "committed_event", "category": "tool", "kind": "tool_end",
                        "session_id": "s1", "subscription_id": "sub1", "seq": i.to_string(),
                        "text": "x".repeat(80)
                    }
                })
                .to_string();
                sender.send_committed(frame);
            }
            assert!(t1.elapsed() < Duration::from_secs(2), "committed enqueue blocked");
            for i in 0..30 {
                sender.send_critical(format!(r#"{{"jsonrpc":"2.0","id":{i},"result":{{"status":"done"}}}}"#));
            }

            let (_, ev_items, ev_bytes, transient_count) = sender.queue_snapshot();
            assert!(ev_items <= limits.max_event_queue_items, "event item cap exceeded: {ev_items}");
            assert!(ev_bytes <= limits.max_event_queue_bytes, "event byte cap exceeded: {ev_bytes}");
            assert!(transient_count <= limits.max_transient_queued, "transient cap exceeded");

            open.store(true, Ordering::SeqCst);
            writer.close_and_join();
            let out = lines.lock().unwrap().clone();

            // 所有控制响应全部送达，未被事件溢出丢弃或饿死。
            for i in 0..30 {
                assert!(
                    out.iter().any(|l| {
                        serde_json::from_str::<Value>(l)
                            .ok()
                            .is_some_and(|v| v.get("id") == Some(&serde_json::json!(i)))
                    }),
                    "missing control response {i}"
                );
            }
            let mut delivered_seqs = std::collections::HashSet::new();
            let mut ranges: Vec<(u64, u64)> = Vec::new();
            let mut saw_gap = false;
            let mut saw_transient_gap = false;
            for line in &out {
                if !line.starts_with('{') {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
                if v["method"] == "event/gap" {
                    saw_gap = true;
                    let p = &v["params"];
                    assert!(p["skipped"].as_u64().unwrap_or(0) > 0);
                    assert!(p.get("reason").and_then(Value::as_str).is_some());
                    if let Some(from) = p.get("from_seq").and_then(Value::as_str).and_then(|s| s.parse::<u64>().ok()) {
                        let to = p["to_seq"].as_str().unwrap().parse::<u64>().unwrap();
                        assert!(p.get("after_seq").is_some(), "gap missing after_seq: {p}");
                        assert_eq!(p["after_seq"], serde_json::json!((from.saturating_sub(1)).to_string()));
                        ranges.push((from, to));
                    } else {
                        saw_transient_gap = true;
                    }
                } else if v["method"] == "session/event"
                    && let Some(seq) = v["params"]["seq"].as_str().and_then(|s| s.parse::<u64>().ok())
                {
                    delivered_seqs.insert(seq);
                }
            }
            assert!(saw_gap && saw_transient_gap, "expected both committed and transient gap notifications");
            // 持久帧零静默丢失：要么在输出里出现，要么落在某条显式 gap 的 [from_seq, to_seq] 区间内。
            for seq in 1..=total {
                if !delivered_seqs.contains(&seq) {
                    assert!(
                        ranges.iter().any(|(lo, hi)| *lo <= seq && seq <= *hi),
                        "committed seq {seq} silently lost without explicit gap"
                    );
                }
            }
        }
    }
}
