"""Async client for a local djg stdio subprocess."""

from __future__ import annotations

import asyncio
from collections import OrderedDict, deque
from collections.abc import AsyncIterator
import contextlib
import json
import os
from pathlib import Path
import shutil
import uuid
from typing import Any, TypedDict, cast


MAX_LINE_BYTES = 8 * 1024 * 1024
CLIENT_PROTOCOL_VERSION = {"major": 1, "minor": 0}
DEFAULT_TIMEOUT = 10.0
DEFAULT_STARTUP_TIMEOUT = 30.0
DEFAULT_INITIALIZE_TIMEOUT = 30.0
DEFAULT_WAIT_TIMEOUT = 60.0
DEFAULT_CACHE_CAPACITY = 128
MAX_SUBSCRIPTION_BUFFER = 512
MAX_REPLAY_PAGE_SIZE = 1000
MAX_SEEN_COMMITTED = 16384
STDERR_TAIL_BYTES = 64 * 1024
U64_MAX_SEQ = str(2**64 - 1)
_POLL_INTERVAL = 0.2
_RETIRED_CAP = 1024


class Session(TypedDict):
    session_id: str
    title: str
    last_seq: str


class SessionPage(TypedDict, total=False):
    sessions: list[Session]
    next_cursor: str


class RunTarget(TypedDict):
    root_session_id: str
    run_id: str
    expected_revision: str


class _RunIdentity(TypedDict):
    event: str
    session_id: str
    run_id: str
    status: str


class RunFinished(_RunIdentity, total=False):
    finish_reason: str
    text: str
    request_count: int
    model_reply_count: int
    model_request_count: int
    retry_count: int
    failed_request_count: int
    input_tokens: int
    output_tokens: int
    total_tokens: int
    cost: float
    currency: str
    restrictions: list[str]
    failure: str


def supports_protocol_version(host: dict[str, int], required: dict[str, int]) -> bool:
    return host["major"] == required["major"] and host["minor"] >= required["minor"]


class DjgError(Exception):
    category = "internal"
    code: object = "internal"


class TimeoutError(DjgError, asyncio.TimeoutError):
    category = "timeout"
    code = "timeout"

    def __init__(
        self,
        message: str,
        *,
        phase: str = "request",
        waited: float | None = None,
        budget: float | None = None,
        child_exited: bool | None = None,
        stderr_tail: str = "",
        method: str | None = None,
    ) -> None:
        super().__init__(message)
        self.phase = phase
        self.waited = waited
        self.budget = budget
        self.child_exited = child_exited
        self.stderr_tail = stderr_tail
        self.method = method


class DisconnectedError(DjgError, ConnectionError):
    category = "disconnected"
    code = "disconnected"


ConnectionClosedError = DisconnectedError


class ProtocolError(DjgError):
    category = "protocol"
    code = "protocol"


class RpcError(DjgError):
    category = "rpc"

    def __init__(
        self,
        code: int,
        client_code: str | None,
        message: str,
        data: dict[str, Any] | None = None,
    ) -> None:
        super().__init__(message)
        self.code = code
        self.rpc_code = code
        self.client_code = client_code
        self.message = message
        self.data = data


class ResultExpiredError(RpcError):
    category = "result_expired"


class RunNotFoundError(RpcError):
    category = "run_not_found"


class TaskFailedError(RpcError):
    category = "task_failed"

    def __init__(
        self,
        code: int = -32010,
        client_code: str | None = "task_failed",
        message: str = "djg run failed",
        data: dict[str, Any] | None = None,
        *,
        result: dict[str, Any] | None = None,
    ) -> None:
        super().__init__(code, client_code, message, data)
        self.result = result


def _rpc_error_from_payload(error: dict[str, Any]) -> RpcError:
    rpc_code = error.get("code")
    if not isinstance(rpc_code, int):
        rpc_code = -32000
    message = error.get("message")
    if not isinstance(message, str):
        message = "djg RPC error"
    raw_data = error.get("data")
    data = raw_data if isinstance(raw_data, dict) else None
    client_code = data.get("client_code") if data is not None else None
    if client_code is not None and not isinstance(client_code, str):
        client_code = None
    if client_code == "result_expired":
        return ResultExpiredError(rpc_code, client_code, message, data)
    if client_code == "run_not_found":
        return RunNotFoundError(rpc_code, client_code, message, data)
    if client_code == "task_failed":
        return TaskFailedError(rpc_code, client_code, message, data)
    return RpcError(rpc_code, client_code, message, data)


def _make_future() -> asyncio.Future[Any]:
    fut: asyncio.Future[Any] = asyncio.get_running_loop().create_future()

    def _consume(f: asyncio.Future[Any]) -> None:
        if not f.cancelled():
            f.exception()

    fut.add_done_callback(_consume)
    return fut


def _resolve_executable(executable: str | Path) -> str:
    raw = os.fspath(executable)
    if os.path.isfile(raw):
        return raw
    found = shutil.which(raw)
    if found:
        return found
    if os.name == "nt" and not raw.lower().endswith(".exe"):
        for candidate in (raw + ".exe",):
            if os.path.isfile(candidate):
                return candidate
        found_exe = shutil.which(raw + ".exe")
        if found_exe:
            return found_exe
    return raw


def _spawn_command(executable: str | Path, cwd: str | Path, env: dict[str, str] | None) -> tuple[str, list[str]]:
    resolved = _resolve_executable(executable)
    if os.name == "nt" and resolved.lower().endswith((".cmd", ".bat")):
        comspec = os.environ.get("COMSPEC", "cmd.exe")
        return comspec, ["/d", "/c", f"{resolved} serve --stdio"]
    return resolved, ["serve", "--stdio"]


def _seq_value(value: object) -> int | None:
    if isinstance(value, bool) or value is None:
        return None
    if isinstance(value, int):
        return value if value >= 0 else None
    if isinstance(value, str) and value.isascii() and value.isdigit():
        return int(value)
    return None


def _seq_text(value: int | str) -> str:
    parsed = _seq_value(value)
    if parsed is None:
        raise ValueError(f"invalid seq: {value!r}")
    return str(parsed)


def _is_transient(ev: dict[str, Any]) -> bool:
    return ev.get("category") == "delta" or ev.get("kind") == "tool_progress"


def _make_gap(
    session_id: str,
    subscription_id: str | None,
    *,
    skipped: int,
    reason: str,
    from_seq: str | None = None,
    to_seq: str | None = None,
    after_seq: str | None = None,
) -> dict[str, Any]:
    gap: dict[str, Any] = {
        "event": "event_gap",
        "kind": "event_gap",
        "category": "gap",
        "session_id": session_id,
        "skipped": max(0, int(skipped)),
        "reason": reason,
    }
    if subscription_id is not None:
        gap["subscription_id"] = subscription_id
    if from_seq is not None:
        gap["from_seq"] = from_seq
    if to_seq is not None:
        gap["to_seq"] = to_seq
    if after_seq is not None:
        gap["after_seq"] = after_seq
    elif from_seq is not None:
        gap["after_seq"] = str(max(0, int(from_seq) - 1))
    return gap


class EventSubscription:
    """订阅服务端 `session/event` 与显式 `event/gap` 的异步迭代器。

    持久事件按 `(session_id, seq)` 在本订阅内去重；发现序号跳变、本地缓冲溢出或服务端
    `event/gap` 时向迭代器投递 `event: "event_gap"`（`category: "gap"`）事件，绝不静默丢序号。
    """

    _SENTINEL = object()

    def __init__(
        self,
        client: Client,
        session_id: str,
        run_id: str | None,
        subscription_id: str,
        *,
        max_buffer: int = MAX_SUBSCRIPTION_BUFFER,
    ) -> None:
        self._client = client
        self.session_id = session_id
        self.run_id = run_id
        self.subscription_id = subscription_id
        self._items: deque[dict[str, Any]] = deque()
        self._maxsize = max(1, int(max_buffer))
        self._wakeup = asyncio.Event()
        self._seen: OrderedDict[tuple[str, str], None] = OrderedDict()
        self._last_seq: dict[str, int] = {}
        self.replay: dict[str, Any] | None = None
        self._closed = False
        self._error: Exception | None = None
        self._close_lock = asyncio.Lock()

    def __aiter__(self) -> EventSubscription:
        return self

    async def __anext__(self) -> dict[str, Any]:
        while True:
            if self._items:
                return self._items.popleft()
            if self._closed:
                if self._error is not None:
                    raise self._error
                raise StopAsyncIteration
            self._wakeup.clear()
            await self._wakeup.wait()

    async def next(self, timeout: float | None = None) -> dict[str, Any] | None:
        try:
            if timeout is None:
                return await self.__anext__()
            return await asyncio.wait_for(self.__anext__(), timeout=timeout)
        except StopAsyncIteration:
            return None

    async def close(self) -> None:
        async with self._close_lock:
            if self._closed:
                return
            await self._client._unsubscribe(self.subscription_id, self)
            self._finish(None)

    async def __aenter__(self) -> EventSubscription:
        return self

    async def __aexit__(self, *_: object) -> None:
        await self.close()

    def _remember_seen(self, key: tuple[str, str]) -> None:
        self._seen[key] = None
        self._seen.move_to_end(key)
        while len(self._seen) > MAX_SEEN_COMMITTED:
            self._seen.popitem(last=False)

    def _queue_gap(self, gap: dict[str, Any], *, at_front: bool = False) -> None:
        for idx, existing in enumerate(self._items):
            if (
                existing.get("category") == "gap"
                and existing.get("session_id") == gap.get("session_id")
                and existing.get("reason") == gap.get("reason")
            ):
                if "from_seq" in gap:
                    lo = int(gap["from_seq"])
                    prev_lo = int(existing["from_seq"]) if "from_seq" in existing else lo
                    existing["from_seq"] = str(min(prev_lo, lo))
                if "to_seq" in gap:
                    hi = int(gap["to_seq"])
                    prev_hi = int(existing["to_seq"]) if "to_seq" in existing else hi
                    existing["to_seq"] = str(max(prev_hi, hi))
                if "from_seq" in existing:
                    existing["after_seq"] = str(max(0, int(existing["from_seq"]) - 1))
                existing["skipped"] = int(existing.get("skipped", 0)) + int(gap.get("skipped", 0))
                if at_front and idx != 0:
                    del self._items[idx]
                    self._items.appendleft(existing)
                self._wakeup.set()
                return
        if at_front:
            self._items.appendleft(gap)
        else:
            self._items.append(gap)
        self._wakeup.set()

    def _drop_from_items(self, index: int, reason: str) -> None:
        removed = self._items[index]
        del self._items[index]
        sid = str(removed.get("session_id") or self.session_id)
        rseq = _seq_value(removed.get("seq"))
        if rseq is not None:
            self._queue_gap(_make_gap(
                sid, self.subscription_id, skipped=1, reason=reason,
                from_seq=str(rseq), to_seq=str(rseq), after_seq=str(max(0, rseq - 1)),
            ), at_front=True)
        else:
            self._queue_gap(_make_gap(sid, self.subscription_id, skipped=1, reason=reason), at_front=True)

    def _push_gap(self, params: dict[str, Any]) -> None:
        sid_raw = params.get("session_id")
        sid = str(sid_raw) if isinstance(sid_raw, str) and sid_raw else (
            self.session_id if self.session_id != "*" else ""
        )
        from_s = _seq_value(params.get("from_seq"))
        to_s = _seq_value(params.get("to_seq"))
        after_s = _seq_value(params.get("after_seq"))
        skipped = params.get("skipped")
        skipped_n = int(skipped) if isinstance(skipped, (int, str)) and str(skipped).isdigit() else 0
        reason = params.get("reason")
        reason_s = reason if isinstance(reason, str) and reason else "server_gap"
        gap = _make_gap(
            sid, self.subscription_id, skipped=skipped_n, reason=reason_s,
            from_seq=str(from_s) if from_s is not None else None,
            to_seq=str(to_s) if to_s is not None else None,
            after_seq=str(after_s) if after_s is not None else None,
        )
        if to_s is not None and sid:
            prev = self._last_seq.get(sid)
            self._last_seq[sid] = max(prev, to_s) if prev is not None else to_s
        self._queue_gap(gap)

    def _push(self, event: dict[str, Any]) -> None:
        if self._closed:
            return
        if event.get("event") == "event_gap" or event.get("category") == "gap":
            self._push_gap(event)
            return
        seq = _seq_value(event.get("seq"))
        if seq is not None:
            sid = str(event.get("session_id") or self.session_id)
            key = (sid, str(seq))
            if key in self._seen:
                return
            self._remember_seen(key)
            last = self._last_seq.get(sid)
            if last is not None and seq > last + 1:
                self._queue_gap(_make_gap(
                    sid, self.subscription_id, skipped=seq - last - 1,
                    from_seq=str(last + 1), to_seq=str(seq - 1), after_seq=str(last),
                    reason="sequence_gap",
                ))
            self._last_seq[sid] = seq if last is None else max(last, seq)
        elif _is_transient(event) and sum(1 for item in self._items if item.get('category') != 'gap') >= self._maxsize:
            sid = str(event.get("session_id") or self.session_id)
            self._queue_gap(_make_gap(sid, self.subscription_id, skipped=1, reason="transient_overflow"))
            return

        non_gap_count = sum(1 for item in self._items if item.get("category") != "gap")
        if non_gap_count >= self._maxsize:
            drop_idx = next((i for i, item in enumerate(self._items) if _is_transient(item)), None)
            if drop_idx is None:
                drop_idx = next(i for i, item in enumerate(self._items) if item.get("category") != "gap")
            self._drop_from_items(drop_idx, "local_buffer_overflow")
        self._items.append(event)
        self._wakeup.set()

    def _finish(self, error: Exception | None) -> None:
        if self._closed:
            return
        self._closed = True
        self._error = error
        self._wakeup.set()


class _ReplayCollector:
    def __init__(self) -> None:
        self.events: list[dict[str, Any]] = []
        self.expected: int | None = None
        self.wakeup = asyncio.Event()


class Client:
    def __init__(
        self,
        process: asyncio.subprocess.Process,
        timeout: float,
        *,
        cache_capacity: int = DEFAULT_CACHE_CAPACITY,
        wait_timeout: float = DEFAULT_WAIT_TIMEOUT,
    ) -> None:
        self._process = process
        self._timeout = timeout
        self._wait_timeout = wait_timeout
        self._cache_capacity = max(1, cache_capacity)
        self._next_id = 0
        self._pending: dict[str, asyncio.Future[Any]] = {}
        self._retired_ids: OrderedDict[str, None] = OrderedDict()
        self._finished: OrderedDict[tuple[str, str], dict[str, Any]] = OrderedDict()
        self._run_waiters: dict[tuple[str, str], set[asyncio.Future[Any]]] = {}
        self._subscriptions: dict[str, EventSubscription] = {}
        self._error: Exception | None = None
        self._close_lock = asyncio.Lock()
        self._closed = False
        self._capabilities: frozenset[str] = frozenset()
        self._stderr_tail = bytearray()
        self._replay_collectors: dict[str, _ReplayCollector] = {}
        self._reader = asyncio.create_task(self._read())
        self._stderr_task = (
            asyncio.create_task(self._read_stderr()) if process.stderr is not None else None
        )

    @property
    def capabilities(self) -> frozenset[str]:
        return self._capabilities

    @staticmethod
    def supports_protocol_version(host: dict[str, int], required: dict[str, int]) -> bool:
        return supports_protocol_version(host, required)

    @classmethod
    async def connect(
        cls,
        workspace: str | Path,
        *,
        executable: str | Path = "djg",
        env: dict[str, str] | None = None,
        timeout: float | None = None,
        startup_timeout: float | None = None,
        initialize_timeout: float | None = None,
        cache_capacity: int = DEFAULT_CACHE_CAPACITY,
        wait_timeout: float = DEFAULT_WAIT_TIMEOUT,
    ) -> Client:
        # 三类预算彻底独立：普通请求 timeout 只约束普通 RPC，initialize 默认 30s，启动默认 30s。
        req_timeout = DEFAULT_TIMEOUT if timeout is None else timeout
        init_timeout = DEFAULT_INITIALIZE_TIMEOUT if initialize_timeout is None else initialize_timeout
        start_timeout = DEFAULT_STARTUP_TIMEOUT if startup_timeout is None else startup_timeout
        exe, args = _spawn_command(executable, workspace, env)
        loop = asyncio.get_running_loop()
        started = loop.time()
        try:
            process = await asyncio.wait_for(
                asyncio.create_subprocess_exec(
                    exe,
                    *args,
                    cwd=workspace,
                    env=None if env is None else {**os.environ, **env},
                    stdin=asyncio.subprocess.PIPE,
                    stdout=asyncio.subprocess.PIPE,
                    stderr=asyncio.subprocess.PIPE,
                    limit=MAX_LINE_BYTES,
                ),
                timeout=max(start_timeout, 0.0),
            )
        except asyncio.TimeoutError:
            waited = loop.time() - started
            raise TimeoutError(
                f"djg startup timed out: phase=startup waited={waited:.3f}s budget={start_timeout:.3f}s "
                f"child_exited=unknown stderr_tail=''",
                phase="startup",
                waited=waited,
                budget=start_timeout,
                child_exited=None,
            ) from None
        client = cls(process, req_timeout, cache_capacity=cache_capacity, wait_timeout=wait_timeout)
        try:
            result = await client._request(
                "initialize",
                {"protocol_version": dict(CLIENT_PROTOCOL_VERSION), "client_name": "dajieguo-python"},
                timeout=init_timeout,
                _phase="initialize",
            )
            version = result.get("protocol_version", {})
            if result.get("type") != "initialized" or not isinstance(version, dict):
                raise ProtocolError("unsupported djg client protocol")
            if not supports_protocol_version(version, CLIENT_PROTOCOL_VERSION):
                raise ProtocolError("unsupported djg client protocol")
            client._capabilities = frozenset(result["capabilities"])
            return client
        except BaseException:
            with contextlib.suppress(Exception):
                await asyncio.wait_for(client.close(), timeout=6.0)
            raise
    async def __aenter__(self) -> Client:
        return self

    async def __aexit__(self, *_: object) -> None:
        await self.close()

    async def ping(self, *, timeout: float | None = None) -> bool:
        return (await self._request("ping", timeout=timeout))["pong"]

    async def create_session(self, workspace: str = ".") -> Session:
        return cast(Session, await self._request("session/create", {"workspace": workspace}))

    async def list_sessions(self, limit: int | None = None, cursor: str | None = None) -> list[Session]:
        return (await self.list_sessions_page(limit=limit, cursor=cursor))["sessions"]

    async def list_sessions_page(self, limit: int | None = None, cursor: str | None = None) -> SessionPage:
        params: dict[str, Any] = {}
        if limit is not None:
            params["limit"] = limit
        if cursor is not None:
            params["cursor"] = cursor
        result = await self._request("session/list", params or None)
        page: SessionPage = {"sessions": result["sessions"]}
        if result.get("next_cursor") is not None:
            page["next_cursor"] = result["next_cursor"]
        return page

    async def iter_sessions(self, limit: int = 100) -> AsyncIterator[Session]:
        cursor: str | None = None
        while True:
            page = await self.list_sessions_page(limit=limit, cursor=cursor)
            for session in page["sessions"]:
                yield session
            cursor = page.get("next_cursor")
            if not cursor:
                return

    async def resume_session(self, session_id: str) -> Session:
        return cast(Session, await self._request("session/resume", {"session_id": session_id}))

    async def start_run(
        self,
        session_id: str,
        text: str,
        *,
        idempotency_key: str | None = None,
        timeout: float | None = None,
    ) -> RunTarget:
        params: dict[str, Any] = {"session_id": session_id, "text": text}
        if idempotency_key is not None:
            params["idempotency_key"] = idempotency_key
        return cast(RunTarget, (await self._request("run/start", params, timeout=timeout))["target"])

    async def cancel_run(self, target: RunTarget, *, timeout: float | None = None) -> str:
        return (await self._request("run/cancel", {"target": target}, timeout=timeout))["result"]

    async def resolve_approval(
        self,
        interaction_id: str,
        call_id: str,
        root_session_id: str,
        policy_revision: int | str,
        decision: str | dict[str, Any] = "allow_once",
        *,
        feedback: str | None = None,
        timeout: float | None = None,
    ) -> str:
        if decision == "deny" and not isinstance(decision, dict):
            decision = {"deny": {"feedback": feedback}}
        params = {
            "interaction_id": interaction_id,
            "call_id": call_id,
            "root_session_id": root_session_id,
            "policy_revision": _seq_text(policy_revision),
            "decision": decision,
        }
        return (await self._request("approval/resolve", params, timeout=timeout))["result"]

    async def resolve_question(
        self,
        interaction_id: str,
        call_id: str,
        root_session_id: str,
        answers: list[list[str]] | None,
        *,
        timeout: float | None = None,
    ) -> str:
        params = {
            "interaction_id": interaction_id,
            "call_id": call_id,
            "root_session_id": root_session_id,
            "answers": answers,
        }
        return (await self._request("question/resolve", params, timeout=timeout))["result"]

    async def run_status(
        self,
        target_or_run_id: RunTarget | str,
        session_id: str | None = None,
        *,
        timeout: float | None = None,
    ) -> dict[str, Any]:
        if isinstance(target_or_run_id, str):
            params: dict[str, Any] = {"run_id": target_or_run_id}
            if session_id is not None:
                params["session_id"] = session_id
        else:
            params = {
                "session_id": target_or_run_id["root_session_id"],
                "run_id": target_or_run_id["run_id"],
            }
        method = "run/status" if "run/status" in self.capabilities else "run/result"
        return await self._request(method, params, timeout=timeout)

    async def run_result(self, target: RunTarget, *, timeout: float | None = None) -> dict[str, Any]:
        return await self._request("run/result", {"session_id": target["root_session_id"], "run_id": target["run_id"]}, timeout=timeout)

    async def subscribe_events(
        self,
        session_id: str,
        *,
        run_id: str | None = None,
        after_seq: int | str | None = None,
        replay_limit: int | None = None,
        max_buffer: int = MAX_SUBSCRIPTION_BUFFER,
    ) -> EventSubscription:
        sub_id = uuid.uuid4().hex
        sub = EventSubscription(self, session_id, run_id, sub_id, max_buffer=max_buffer)
        params: dict[str, Any] = {"session_id": session_id, "subscription_id": sub_id}
        if run_id is not None:
            params["run_id"] = run_id
        if after_seq is not None:
            after_text = _seq_text(after_seq)
            params["after_seq"] = after_text
            if session_id != "*":
                sub._last_seq[session_id] = int(after_text)
        if replay_limit is not None:
            params["replay_limit"] = max(1, min(int(replay_limit), MAX_REPLAY_PAGE_SIZE))
        self._subscriptions[sub_id] = sub
        try:
            result = await self._request("event/subscribe", params)
        except BaseException:
            self._subscriptions.pop(sub_id, None)
            sub._finish(None)
            raise
        if isinstance(result.get("replay"), dict):
            sub.replay = result["replay"]
        if after_seq is None and session_id != "*" and session_id not in sub._last_seq:
            watermark = _seq_value(result.get("watermark_seq"))
            if watermark is not None:
                sub._last_seq[session_id] = watermark
        server_sub_id = result.get("subscription_id")
        if isinstance(server_sub_id, str) and server_sub_id != sub_id:
            self._subscriptions.pop(sub_id, None)
            sub.subscription_id = server_sub_id
            self._subscriptions[server_sub_id] = sub
        return sub

    async def read_events_page(
        self,
        session_id: str,
        *,
        after_seq: int | str | None = None,
        limit: int = 200,
        run_id: str | None = None,
        until_seq: int | str | None = None,
        cursor: str | None = None,
        timeout: float | None = None,
    ) -> dict[str, Any]:
        """按序号升序读取一页已提交事件（封装 `event/subscribe` 固定上界回放，不创建实时订阅）。"""
        if not session_id or session_id == "*":
            raise ValueError("read_events requires a specific session_id")
        raw_after = after_seq if after_seq is not None else (cursor if cursor is not None else "0")
        after_text = _seq_text(raw_after)
        page_limit = max(1, min(int(limit), MAX_REPLAY_PAGE_SIZE))
        until_text = _seq_text(until_seq) if until_seq is not None else U64_MAX_SEQ
        sub_id = f"replay-{uuid.uuid4().hex}"
        collector = _ReplayCollector()
        self._replay_collectors[sub_id] = collector
        params: dict[str, Any] = {
            "session_id": session_id,
            "subscription_id": sub_id,
            "after_seq": after_text,
            "replay_until_seq": until_text,
            "replay_limit": page_limit,
        }
        if run_id is not None:
            params["run_id"] = run_id
        req_budget = self._timeout if timeout is None else timeout
        loop = asyncio.get_running_loop()
        started = loop.time()
        deadline = started + max(req_budget, 0.0)
        try:
            result = await self._request("event/subscribe", params, timeout=req_budget)
            window = result.get("replay") if isinstance(result.get("replay"), dict) else {}
            expected = int(window.get("count") or 0)
            collector.expected = expected
            collector.wakeup.set()
            while len(collector.events) < expected:
                if self._error is not None:
                    raise self._error
                remaining = deadline - loop.time()
                if remaining <= 0:
                    waited = loop.time() - started
                    raise self._timeout_error("request", "event/subscribe", waited, req_budget)
                collector.wakeup.clear()
                try:
                    await asyncio.wait_for(collector.wakeup.wait(), timeout=remaining)
                except asyncio.TimeoutError:
                    waited = loop.time() - started
                    raise self._timeout_error("request", "event/subscribe", waited, req_budget) from None
            seen: set[tuple[str, str]] = set()
            events: list[dict[str, Any]] = []
            for ev in collector.events[:expected]:
                seq = _seq_value(ev.get("seq"))
                key = (str(ev.get("session_id") or session_id), str(seq) if seq is not None else "")
                if seq is not None and key in seen:
                    continue
                if seq is not None:
                    seen.add(key)
                events.append(ev)
            return {
                "events": events,
                "count": len(events),
                "next_after_seq": window.get("next_after_seq"),
                "watermark_seq": result.get("watermark_seq"),
                "first_seq": window.get("first_seq"),
                "truncated": bool(window.get("truncated", False)),
            }
        finally:
            self._replay_collectors.pop(sub_id, None)

    async def read_events(
        self,
        session_id: str,
        *,
        after_seq: int | str | None = None,
        limit: int = 200,
        run_id: str | None = None,
        until_seq: int | str | None = None,
        cursor: str | None = None,
        max_pages: int | None = None,
        timeout: float | None = None,
    ) -> list[dict[str, Any]]:
        """自动翻页补读已提交事件并按 `(session_id, seq)` 去重；`max_pages` 可限制最多读取页数。"""
        after = after_seq if after_seq is not None else (cursor if cursor is not None else "0")
        cursor_text = _seq_text(after)
        out: list[dict[str, Any]] = []
        seen: set[tuple[str, str]] = set()
        pages = 0
        while True:
            page = await self.read_events_page(
                session_id, after_seq=cursor_text, limit=limit, run_id=run_id, until_seq=until_seq, timeout=timeout
            )
            for ev in page["events"]:
                seq = _seq_value(ev.get("seq"))
                key = (str(ev.get("session_id") or session_id), str(seq) if seq is not None else "")
                if seq is not None and key in seen:
                    continue
                if seq is not None:
                    seen.add(key)
                out.append(ev)
            pages += 1
            next_cursor = page.get("next_after_seq")
            if (
                not next_cursor
                or str(next_cursor) == cursor_text
                or (max_pages is not None and pages >= max_pages)
            ):
                break
            cursor_text = _seq_text(next_cursor)
        return out

    async def get_terminal(
        self,
        target_or_run_id: RunTarget | str,
        session_id: str | None = None,
        *,
        timeout: float | None = None,
    ) -> dict[str, Any] | None:
        """直接查询服务端 `run/status`（退回 `run/result`）核对终态；仍在运行返回 None，不依赖事件流。"""
        if isinstance(target_or_run_id, str):
            params: dict[str, Any] = {"run_id": target_or_run_id}
            if session_id is not None:
                params["session_id"] = session_id
        else:
            params = {
                "session_id": target_or_run_id["root_session_id"],
                "run_id": target_or_run_id["run_id"],
            }
        method = "run/status" if "run/status" in self.capabilities else "run/result"
        result = await self._request(method, params, timeout=timeout)
        if not isinstance(result, dict) or result.get("status") == "running":
            return None
        self._record_finish(result)
        return result

    async def _unsubscribe(self, sub_id: str, sub: EventSubscription) -> None:
        if self._subscriptions.get(sub_id) is sub:
            self._subscriptions.pop(sub_id, None)
        if self._error is None and not self._closed:
            try:
                await self._request("event/unsubscribe", {"subscription_id": sub_id}, timeout=min(self._timeout, 5.0))
            except Exception:
                pass

    def _format_finished(self, result: dict[str, Any], raise_on_failure: bool) -> RunFinished:
        copied = dict(result)
        if raise_on_failure and copied.get("status") == "failed":
            raise TaskFailedError(
                -32010,
                "task_failed",
                f"djg run failed: {copied.get('run_id', '')}",
                result=copied,
            )
        return cast(RunFinished, copied)

    async def wait_run(
        self,
        target: RunTarget,
        *,
        timeout: float | None = None,
        raise_on_failure: bool = False,
    ) -> RunFinished:
        effective_timeout = self._wait_timeout if timeout is None else timeout
        loop = asyncio.get_running_loop()
        deadline = loop.time() + effective_timeout
        key = (target["root_session_id"], target["run_id"])
        query_method = "run/status" if "run/status" in self.capabilities else (
            "run/result" if "run/result" in self.capabilities else None
        )
        while True:
            if key in self._finished:
                return self._format_finished(self._finished[key], raise_on_failure)
            self._check_connected()
            remaining = deadline - loop.time()
            if remaining <= 0:
                raise TimeoutError("waiting for djg run timed out")
            if query_method is not None:
                try:
                    status = await self._request(
                        query_method,
                        {"session_id": key[0], "run_id": key[1]},
                        timeout=max(min(remaining, self._timeout), 0.001),
                    )
                except (ResultExpiredError, RunNotFoundError, TaskFailedError):
                    raise
                except TimeoutError:
                    if loop.time() >= deadline:
                        raise TimeoutError("waiting for djg run timed out") from None
                    continue
                if not isinstance(status, dict):
                    raise ProtocolError("invalid run/status result")
                if status.get("status") != "running":
                    return self._record_finish(status, raise_on_failure)
            future = _make_future()
            waiters = self._run_waiters.setdefault(key, set())
            waiters.add(future)
            try:
                if key in self._finished:
                    continue
                try:
                    await asyncio.wait_for(future, timeout=min(_POLL_INTERVAL, max(remaining, 0.001)))
                except asyncio.TimeoutError:
                    pass
            finally:
                waiters.discard(future)
                if not waiters:
                    self._run_waiters.pop(key, None)

    async def close(self) -> None:
        async with self._close_lock:
            if self._closed:
                return
            try:
                process = self._process
                close_budget = min(self._timeout, 3.0)
                if process.returncode is None and self._error is None:
                    try:
                        await self._request("shutdown", timeout=close_budget)
                        await asyncio.wait_for(asyncio.shield(process.wait()), close_budget)
                    except Exception:
                        pass
                if process.returncode is None:
                    try:
                        process.kill()
                    except (ProcessLookupError, OSError):
                        pass
                    try:
                        await asyncio.wait_for(asyncio.shield(process.wait()), 3.0)
                    except Exception:
                        pass
                if process.stdin is not None:
                    try:
                        process.stdin.close()
                    except Exception:
                        pass
                if not self._reader.done():
                    try:
                        await asyncio.wait_for(asyncio.shield(self._reader), 5)
                    except Exception:
                        self._reader.cancel()
                self._fail(DisconnectedError("djg closed"))
                if self._stderr_task is not None and not self._stderr_task.done():
                    self._stderr_task.cancel()
                    with contextlib.suppress(asyncio.CancelledError, Exception):
                        await self._stderr_task
            finally:
                self._closed = True

    def _check_connected(self) -> None:
        if self._error is not None:
            raise self._error
        if self._closed:
            raise DisconnectedError("djg closed")

    def _stderr_text(self) -> str:
        return bytes(self._stderr_tail).decode("utf-8", errors="replace")[-2000:]

    def _child_exited(self) -> tuple[bool, str]:
        rc = self._process.returncode
        return (rc is not None), ("false" if rc is None else f"true(returncode={rc})")

    def _timeout_error(
        self, phase: str, method: str | None, waited: float, budget: float
    ) -> TimeoutError:
        exited, exited_text = self._child_exited()
        tail = self._stderr_text()
        label = "djg initialize handshake timed out" if phase == "initialize" else (
            "djg startup timed out" if phase == "startup" else "djg request timed out"
        )
        method_part = f" method={method}" if method else ""
        msg = (
            f"{label}: phase={phase}{method_part} waited={waited:.3f}s budget={budget:.3f}s "
            f"child_exited={exited_text} stderr_tail={tail!r}"
        )
        return TimeoutError(
            msg, phase=phase, waited=waited, budget=budget,
            child_exited=exited, stderr_tail=tail, method=method,
        )

    async def _read_stderr(self) -> None:
        stream = self._process.stderr
        if stream is None:
            return
        try:
            while True:
                chunk = await stream.read(16384)
                if not chunk:
                    break
                self._stderr_tail.extend(chunk)
                if len(self._stderr_tail) > STDERR_TAIL_BYTES:
                    del self._stderr_tail[: len(self._stderr_tail) - STDERR_TAIL_BYTES]
        except (asyncio.CancelledError, OSError, ValueError):
            pass

    async def _request(
        self,
        method: str,
        params: dict[str, Any] | None = None,
        *,
        timeout: float | None = None,
        _phase: str = "request",
    ) -> dict[str, Any]:
        self._check_connected()
        if method not in ("initialize", "shutdown") and method not in self.capabilities:
            raise RpcError(-32601, "not_supported", f"djg does not advertise {method}")
        self._next_id += 1
        request_id = str(self._next_id)
        frame: dict[str, Any] = {"jsonrpc": "2.0", "id": request_id, "method": method}
        if params is not None:
            frame["params"] = params
        data = json.dumps(frame, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
        if len(data) > 1024 * 1024:
            raise ValueError("djg request exceeds 1 MiB")
        req_timeout = self._timeout if timeout is None else timeout
        phase = "initialize" if method == "initialize" else _phase
        loop = asyncio.get_running_loop()
        started = loop.time()
        deadline = started + max(req_timeout, 0.0)
        future = _make_future()
        self._pending[request_id] = future
        try:
            assert self._process.stdin is not None
            self._process.stdin.write(data + b"\n")
            drain_budget = max(deadline - loop.time(), 0.0)
            await asyncio.wait_for(self._process.stdin.drain(), drain_budget)
            remaining = deadline - loop.time()
            if remaining <= 0:
                if future.done():
                    return future.result()
                raise asyncio.TimeoutError
            return await asyncio.wait_for(future, remaining)
        except asyncio.TimeoutError:
            self._retire(request_id)
            raise self._timeout_error(phase, method, loop.time() - started, req_timeout) from None
        except asyncio.CancelledError:
            self._retire(request_id)
            raise
        except (BrokenPipeError, OSError) as exc:
            failure = DisconnectedError(
                f"djg connection broken (phase={phase}, method={method}): {type(exc).__name__}; "
                f"stderr_tail={self._stderr_text()!r}"
            )
            self._fail(failure)
            raise failure from None
        finally:
            self._pending.pop(request_id, None)
            if future.done() and not future.cancelled():
                with contextlib.suppress(Exception):
                    future.exception()
    def _retire(self, request_id: str) -> None:
        self._retired_ids[request_id] = None
        self._retired_ids.move_to_end(request_id)
        while len(self._retired_ids) > _RETIRED_CAP:
            self._retired_ids.popitem(last=False)

    async def _read(self) -> None:
        assert self._process.stdout is not None
        failure: Exception = DisconnectedError("djg closed its stdout")
        try:
            while True:
                try:
                    raw = await self._process.stdout.readuntil(b"\n")
                except asyncio.IncompleteReadError as exc:
                    if exc.partial:
                        failure = DisconnectedError("djg stdout closed with partial frame")
                    else:
                        failure = DisconnectedError("djg closed its stdout")
                    break
                except asyncio.LimitOverrunError:
                    failure = ProtocolError("djg response exceeds 8 MiB line limit")
                    break
                line = raw[:-1]
                if line.endswith(b"\r"):
                    line = line[:-1]
                if len(line) > MAX_LINE_BYTES:
                    failure = ProtocolError("djg response exceeds 8 MiB line limit")
                    break
                if not line.strip():
                    continue
                try:
                    text = line.decode("utf-8")
                    frame = json.loads(text)
                except (UnicodeDecodeError, ValueError):
                    failure = ProtocolError("invalid JSON from djg")
                    break
                if not isinstance(frame, dict) or frame.get("jsonrpc") != "2.0":
                    failure = ProtocolError("invalid JSON-RPC envelope")
                    break
                method = frame.get("method")
                try:
                    if method == "run/finished":
                        params = frame.get("params")
                        if not isinstance(params, dict):
                            raise ProtocolError("invalid run/finished params")
                        self._record_finish(params)
                    elif method == "session/event":
                        params = frame.get("params")
                        if isinstance(params, dict):
                            self._deliver_event(params)
                    elif method == "event/gap":
                        params = frame.get("params")
                        if not isinstance(params, dict):
                            raise ProtocolError("invalid event/gap params")
                        self._deliver_gap(params)
                    elif method is None and "id" in frame:
                        self._respond(frame)
                except ProtocolError as exc:
                    failure = exc
                    break
        except (OSError, ValueError) as exc:
            failure = DisconnectedError(f"djg connection error: {type(exc).__name__}")
        except Exception as exc:
            failure = DisconnectedError(f"djg reader error: {type(exc).__name__}")
        finally:
            if isinstance(failure, DisconnectedError) and "stderr_tail=" not in str(failure):
                await asyncio.sleep(0.05)
                failure.args = (
                    f"{failure} (returncode={self._process.returncode}, stderr_tail={self._stderr_text()!r})",
                )
            self._fail(failure)
            if isinstance(failure, ProtocolError) and self._process.returncode is None:
                try:
                    self._process.kill()
                except (ProcessLookupError, OSError):
                    pass

    def _fail(self, failure: Exception) -> None:
        if self._error is None:
            self._error = failure
        failure = self._error
        for future in self._pending.values():
            if not future.done():
                future.set_exception(failure)
        for waiters in self._run_waiters.values():
            for future in waiters:
                if not future.done():
                    future.set_exception(failure)
        for sub in list(self._subscriptions.values()):
            sub._finish(failure)
        for collector in list(self._replay_collectors.values()):
            collector.wakeup.set()

    def _deliver_gap(self, params: dict[str, Any]) -> None:
        gap_sub = params.get("subscription_id")
        gap_sid = params.get("session_id")
        for sub in list(self._subscriptions.values()):
            if isinstance(gap_sub, str) and gap_sub and gap_sub != sub.subscription_id:
                continue
            if isinstance(gap_sid, str) and gap_sid and sub.session_id not in (gap_sid, "*"):
                continue
            sub._push_gap(params)

    def _deliver_event(self, params: dict[str, Any]) -> None:
        sub_id = params.get("subscription_id")
        if isinstance(sub_id, str) and sub_id in self._replay_collectors:
            collector = self._replay_collectors[sub_id]
            collector.events.append(params)
            collector.wakeup.set()
            return
        if isinstance(sub_id, str) and sub_id in self._subscriptions:
            self._subscriptions[sub_id]._push(params)
            return
        sid = params.get("session_id")
        rid = params.get("run_id")
        for sub in list(self._subscriptions.values()):
            if sub.session_id not in (sid, "*"):
                continue
            if sub.run_id is not None and sub.run_id != rid:
                continue
            sub._push(params)

    def _record_finish(self, result: dict[str, Any], raise_on_failure: bool = False) -> dict[str, Any]:
        run_id = result.get("run_id")
        session_id = result.get("session_id")
        if not run_id or not session_id or result.get("status") == "running":
            return dict(result)
        key = (session_id, run_id)
        self._finished[key] = dict(result)
        self._finished.move_to_end(key)
        while len(self._finished) > self._cache_capacity:
            self._finished.popitem(last=False)
        for future in self._run_waiters.get(key, ()):
            if not future.done():
                future.set_result(result)
        return self._format_finished(self._finished[key], raise_on_failure)

    def _respond(self, frame: dict[str, Any]) -> None:
        raw_id = frame["id"]
        request_id = raw_id if isinstance(raw_id, str) else str(raw_id)
        future = self._pending.get(request_id)
        if future is None or future.done():
            if request_id in self._retired_ids:
                return
            raise ProtocolError(f"unknown response id: {request_id}")
        if "error" in frame:
            error = frame["error"]
            if not isinstance(error, dict):
                raise ProtocolError("invalid error object")
            future.set_exception(_rpc_error_from_payload(error))
        else:
            future.set_result(frame.get("result"))
