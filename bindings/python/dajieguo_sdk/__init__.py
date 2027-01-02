"""Async client for a local djg stdio subprocess."""

from __future__ import annotations

import asyncio
from collections import OrderedDict
from collections.abc import AsyncIterator
import json
import os
from pathlib import Path
import shutil
import uuid
from typing import Any, TypedDict, cast


MAX_LINE_BYTES = 8 * 1024 * 1024
CLIENT_PROTOCOL_VERSION = {"major": 1, "minor": 0}
DEFAULT_WAIT_TIMEOUT = 60.0
DEFAULT_CACHE_CAPACITY = 128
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


class EventSubscription:
    """订阅服务端 `event/subscribe` 推送的异步迭代器，元素为 `session/event` 的 params 字典。"""

    _SENTINEL = object()

    def __init__(self, client: Client, session_id: str, run_id: str | None, subscription_id: str) -> None:
        self._client = client
        self.session_id = session_id
        self.run_id = run_id
        self.subscription_id = subscription_id
        self._queue: asyncio.Queue[Any] = asyncio.Queue(maxsize=512)
        self._closed = False
        self._error: Exception | None = None
        self._close_lock = asyncio.Lock()

    def __aiter__(self) -> EventSubscription:
        return self

    async def __anext__(self) -> dict[str, Any]:
        while True:
            item = await self._queue.get()
            if item is self._SENTINEL:
                if self._error is not None:
                    raise self._error
                raise StopAsyncIteration
            return cast(dict[str, Any], item)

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

    def _push(self, event: dict[str, Any]) -> None:
        if self._closed:
            return
        if self._queue.full():
            category = event.get("category")
            if category == "delta" or event.get("kind") == "tool_progress":
                return
            try:
                dropped = self._queue.get_nowait()
                if dropped is self._SENTINEL:
                    self._queue.put_nowait(dropped)
                    return
            except asyncio.QueueEmpty:
                pass
        try:
            self._queue.put_nowait(event)
        except asyncio.QueueFull:
            pass

    def _finish(self, error: Exception | None) -> None:
        if self._closed:
            return
        self._closed = True
        self._error = error
        while self._queue.full():
            try:
                self._queue.get_nowait()
            except asyncio.QueueEmpty:
                break
        self._queue.put_nowait(self._SENTINEL)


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
        self._reader = asyncio.create_task(self._read())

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
        timeout: float = 10,
        cache_capacity: int = DEFAULT_CACHE_CAPACITY,
        wait_timeout: float = DEFAULT_WAIT_TIMEOUT,
    ) -> Client:
        exe, args = _spawn_command(executable, workspace, env)
        process = await asyncio.create_subprocess_exec(
            exe,
            *args,
            cwd=workspace,
            env=None if env is None else {**os.environ, **env},
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            limit=MAX_LINE_BYTES,
        )
        client = cls(process, timeout, cache_capacity=cache_capacity, wait_timeout=wait_timeout)
        try:
            result = await client._request(
                "initialize",
                {"protocol_version": dict(CLIENT_PROTOCOL_VERSION), "client_name": "dajieguo-python"},
            )
            version = result.get("protocol_version", {})
            if result.get("type") != "initialized" or not isinstance(version, dict):
                raise ProtocolError("unsupported djg client protocol")
            if not supports_protocol_version(version, CLIENT_PROTOCOL_VERSION):
                raise ProtocolError("unsupported djg client protocol")
            client._capabilities = frozenset(result["capabilities"])
            return client
        except BaseException:
            await client.close()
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

    async def subscribe_events(self, session_id: str, *, run_id: str | None = None) -> EventSubscription:
        sub_id = uuid.uuid4().hex
        sub = EventSubscription(self, session_id, run_id, sub_id)
        self._subscriptions[sub_id] = sub
        params: dict[str, Any] = {"session_id": session_id, "subscription_id": sub_id}
        if run_id is not None:
            params["run_id"] = run_id
        try:
            result = await self._request("event/subscribe", params)
        except BaseException:
            self._subscriptions.pop(sub_id, None)
            sub._finish(None)
            raise
        server_sub_id = result.get("subscription_id")
        if isinstance(server_sub_id, str) and server_sub_id != sub_id:
            self._subscriptions.pop(sub_id, None)
            sub.subscription_id = server_sub_id
            self._subscriptions[server_sub_id] = sub
        return sub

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
                if process.returncode is None and self._error is None:
                    try:
                        await self._request("shutdown")
                        await asyncio.wait_for(asyncio.shield(process.wait()), self._timeout)
                    except Exception:
                        pass
                if process.returncode is None:
                    try:
                        process.kill()
                    except (ProcessLookupError, OSError):
                        pass
                    try:
                        await asyncio.wait_for(asyncio.shield(process.wait()), 5)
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
            finally:
                self._closed = True

    def _check_connected(self) -> None:
        if self._error is not None:
            raise self._error
        if self._closed:
            raise DisconnectedError("djg closed")

    async def _request(
        self, method: str, params: dict[str, Any] | None = None, *, timeout: float | None = None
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
        future = _make_future()
        self._pending[request_id] = future
        try:
            assert self._process.stdin is not None
            self._process.stdin.write(data + b"\n")
            await asyncio.wait_for(self._process.stdin.drain(), req_timeout)
            return await asyncio.wait_for(future, req_timeout)
        except asyncio.TimeoutError:
            self._retire(request_id)
            raise TimeoutError(f"djg request timed out: {method}") from None
        except asyncio.CancelledError:
            self._retire(request_id)
            raise
        except (BrokenPipeError, OSError) as exc:
            failure = DisconnectedError(f"djg connection broken: {type(exc).__name__}")
            self._fail(failure)
            raise failure from None
        finally:
            self._pending.pop(request_id, None)
            if future.done() and not future.cancelled():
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

    def _deliver_event(self, params: dict[str, Any]) -> None:
        sub_id = params.get("subscription_id")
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
