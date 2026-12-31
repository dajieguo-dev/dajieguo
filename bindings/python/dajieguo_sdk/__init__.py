"""Async client for a local djg stdio subprocess."""

from __future__ import annotations

import asyncio
import json
import os
from collections import OrderedDict
from pathlib import Path
from typing import Any, TypedDict, cast


class Session(TypedDict):
    session_id: str
    title: str
    last_seq: str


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


class RpcError(Exception):
    def __init__(self, code: int, client_code: str | None, message: str) -> None:
        super().__init__(message)
        self.code = code
        self.client_code = client_code


class Client:
    def __init__(self, process: asyncio.subprocess.Process, timeout: float) -> None:
        self._process = process
        self._timeout = timeout
        self._next_id = 0
        self._pending: dict[str, asyncio.Future[dict[str, Any]]] = {}
        self._finished: OrderedDict[tuple[str, str], RunFinished] = OrderedDict()
        self._run_waiters: dict[tuple[str, str], set[asyncio.Future[RunFinished]]] = {}
        self._error: Exception | None = None
        self._close_lock = asyncio.Lock()
        self._capabilities: frozenset[str] = frozenset()
        self._reader = asyncio.create_task(self._read())

    @property
    def capabilities(self) -> frozenset[str]:
        return self._capabilities

    @classmethod
    async def connect(
        cls,
        workspace: str | Path,
        *,
        executable: str | Path = "djg",
        env: dict[str, str] | None = None,
        timeout: float = 10,
    ) -> Client:
        process = await asyncio.create_subprocess_exec(
            executable,
            "serve",
            "--stdio",
            cwd=workspace,
            env=None if env is None else {**os.environ, **env},
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            limit=8 * 1024 * 1024,
        )
        client = cls(process, timeout)
        try:
            result = await client._request(
                "initialize", {"protocol_version": {"major": 1, "minor": 0}, "client_name": "dajieguo-python"}
            )
            version = result.get("protocol_version", {})
            if result.get("type") != "initialized" or version.get("major") != 1:
                raise ConnectionError("unsupported djg client protocol")
            client._capabilities = frozenset(result["capabilities"])
            return client
        except BaseException:
            await client.close()
            raise

    async def __aenter__(self) -> Client:
        return self

    async def __aexit__(self, *_: object) -> None:
        await self.close()

    async def ping(self) -> bool:
        return (await self._request("ping"))["pong"]

    async def create_session(self, workspace: str = ".") -> Session:
        return cast(Session, await self._request("session/create", {"workspace": workspace}))

    async def list_sessions(self) -> list[Session]:
        return (await self._request("session/list"))["sessions"]

    async def resume_session(self, session_id: str) -> Session:
        return cast(Session, await self._request("session/resume", {"session_id": session_id}))

    async def start_run(self, session_id: str, text: str) -> RunTarget:
        return (await self._request("run/start", {"session_id": session_id, "text": text}))["target"]

    async def cancel_run(self, target: RunTarget) -> str:
        return (await self._request("run/cancel", {"target": target}))["result"]

    async def wait_run(self, target: RunTarget, *, timeout: float | None = None) -> RunFinished:
        key = (target["root_session_id"], target["run_id"])
        if key in self._finished:
            return self._finished[key].copy()
        self._check_connected()
        future: asyncio.Future[RunFinished] = asyncio.get_running_loop().create_future()
        waiters = self._run_waiters.setdefault(key, set())
        waiters.add(future)
        try:
            return (await asyncio.wait_for(future, timeout)).copy()
        finally:
            waiters.discard(future)
            if not waiters:
                self._run_waiters.pop(key, None)

    async def close(self) -> None:
        async with self._close_lock:
            process = self._process
            if process.returncode is None:
                try:
                    await self._request("shutdown")
                    await asyncio.wait_for(process.wait(), self._timeout)
                except (OSError, RpcError, asyncio.TimeoutError):
                    try:
                        process.kill()
                    except ProcessLookupError:
                        pass
                    await process.wait()
            if process.stdin is not None:
                process.stdin.close()
            await self._reader

    def _check_connected(self) -> None:
        if self._error is not None:
            raise self._error

    async def _request(self, method: str, params: dict[str, Any] | None = None) -> dict[str, Any]:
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
        future: asyncio.Future[dict[str, Any]] = asyncio.get_running_loop().create_future()
        self._pending[request_id] = future
        try:
            assert self._process.stdin is not None
            self._process.stdin.write(data + b"\n")
            await asyncio.wait_for(self._process.stdin.drain(), self._timeout)
            return await asyncio.wait_for(future, self._timeout)
        finally:
            self._pending.pop(request_id, None)
            if future.done() and not future.cancelled():
                future.exception()

    async def _read(self) -> None:
        assert self._process.stdout is not None
        failure = ConnectionError("djg closed its stdout")
        try:
            while line := await self._process.stdout.readline():
                if not line.strip():
                    continue
                frame = json.loads(line)
                if not isinstance(frame, dict) or frame.get("jsonrpc") != "2.0":
                    raise ValueError("invalid JSON-RPC envelope")
                if frame.get("method") == "run/finished":
                    self._record_finish(frame["params"])
                elif "id" in frame:
                    self._respond(frame)
        except (ValueError, TypeError, KeyError, OSError, AttributeError) as exc:
            failure = ConnectionError(f"invalid or unreadable djg response: {type(exc).__name__}")
        finally:
            self._error = failure
            for future in self._pending.values():
                if not future.done():
                    future.set_exception(failure)
            for waiters in self._run_waiters.values():
                for future in waiters:
                    if not future.done():
                        future.set_exception(failure)

    def _record_finish(self, result: RunFinished) -> None:
        run_id = result.get("run_id")
        if not run_id:
            return
        key = (result["session_id"], run_id)
        self._finished[key] = result
        self._finished.move_to_end(key)
        if len(self._finished) > 128:
            self._finished.popitem(last=False)
        for future in self._run_waiters.get(key, ()):
            if not future.done():
                future.set_result(result)

    def _respond(self, frame: dict[str, Any]) -> None:
        future = self._pending.get(frame["id"])
        if future is None or future.done():
            return
        if "error" in frame:
            error = frame["error"]
            future.set_exception(RpcError(error["code"], error.get("data", {}).get("client_code"), error["message"]))
        else:
            future.set_result(frame["result"])
