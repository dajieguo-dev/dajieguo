import { spawn } from "node:child_process";
import { existsSync } from "node:fs";

export const MAX_LINE_BYTES = 8 * 1024 * 1024;
export const CLIENT_PROTOCOL_VERSION = Object.freeze({ major: 1, minor: 0 });
const POLL_INTERVAL_MS = 200;
const RETIRED_CAP = 1024;
const DEFAULT_WAIT_TIMEOUT_MS = 60_000;

export function supportsProtocolVersion(host, required) {
  return host.major === required.major && host.minor >= required.minor;
}

export class DjgError extends Error {
  constructor(message, code, category) {
    super(message);
    this.name = new.target.name;
    this.code = code;
    this.category = category;
  }
}

export class TimeoutError extends DjgError {
  constructor(message = "djg operation timed out") {
    super(message, "timeout", "timeout");
  }
}

export class DisconnectedError extends DjgError {
  constructor(message = "djg closed its stdout") {
    super(message, "disconnected", "disconnected");
  }
}

export const ConnectionClosedError = DisconnectedError;

export class ProtocolError extends DjgError {
  constructor(message) {
    super(message, "protocol", "protocol");
  }
}

export class RpcError extends DjgError {
  constructor(code, clientCode, message, data) {
    super(message, code, "rpc");
    this.code = code;
    this.rpcCode = code;
    this.clientCode = clientCode;
    this.data = data;
  }
}

export class ResultExpiredError extends RpcError {
  constructor(code, clientCode, message, data) {
    super(code, clientCode, message, data);
    this.category = "result_expired";
  }
}

export class RunNotFoundError extends RpcError {
  constructor(code, clientCode, message, data) {
    super(code, clientCode, message, data);
    this.category = "run_not_found";
  }
}

export class TaskFailedError extends RpcError {
  constructor(code = -32010, clientCode = "task_failed", message = "djg run failed", data, result) {
    super(code, clientCode, message, data);
    this.category = "task_failed";
    this.result = result;
  }
}

function rpcErrorFromPayload(error) {
  const code = typeof error?.code === "number" ? error.code : -32000;
  const message = typeof error?.message === "string" ? error.message : "djg RPC error";
  const data = error?.data && typeof error.data === "object" ? error.data : undefined;
  const clientCode = typeof data?.client_code === "string" ? data.client_code : undefined;
  if (clientCode === "result_expired") return new ResultExpiredError(code, clientCode, message, data);
  if (clientCode === "run_not_found") return new RunNotFoundError(code, clientCode, message, data);
  if (clientCode === "task_failed") return new TaskFailedError(code, clientCode, message, data);
  return new RpcError(code, clientCode, message, data);
}

function runKey(sessionId, runId) {
  return JSON.stringify([sessionId, runId]);
}

function resolveExecutable(executable) {
  if (existsSync(executable)) return executable;
  if (process.platform === "win32" && !executable.toLowerCase().endsWith(".exe")) {
    const withExe = executable + ".exe";
    if (existsSync(withExe)) return withExe;
  }
  return executable;
}

function spawnServer(executable, workspace, env) {
  const resolved = resolveExecutable(executable);
  if (process.platform === "win32" && /\.(cmd|bat)$/i.test(resolved)) {
    const comspec = process.env.ComSpec || "cmd.exe";
    return spawn(comspec, ["/d", "/c", `${resolved} serve --stdio`], {
      cwd: workspace,
      env: env === undefined ? process.env : { ...process.env, ...env },
      stdio: ["pipe", "pipe", "inherit"],
      windowsHide: true,
    });
  }
  return spawn(resolved, ["serve", "--stdio"], {
    cwd: workspace,
    env: env === undefined ? process.env : { ...process.env, ...env },
    stdio: ["pipe", "pipe", "inherit"],
    windowsHide: true,
  });
}

export class EventSubscription {
  #queue = [];
  #waiters = [];
  #closed = false;
  #error;

  constructor(owner, subscriptionId, sessionId, runId) {
    this._owner = owner;
    this.subscriptionId = subscriptionId;
    this.sessionId = sessionId;
    this.runId = runId;
  }

  [Symbol.asyncIterator]() {
    return this;
  }

  next() {
    if (this.#queue.length > 0) {
      return Promise.resolve({ value: this.#queue.shift(), done: false });
    }
    if (this.#closed) {
      if (this.#error) return Promise.reject(this.#error);
      return Promise.resolve({ value: undefined, done: true });
    }
    return new Promise((resolve, reject) => this.#waiters.push({ resolve, reject }));
  }

  return() {
    return this.close().then(() => ({ value: undefined, done: true }));
  }

  _push(event) {
    if (this.#closed) return;
    if (this.#waiters.length > 0) {
      const waiter = this.#waiters.shift();
      waiter.resolve({ value: event, done: false });
      return;
    }
    if (this.#queue.length >= 512) {
      if (event.category === "delta" || event.kind === "tool_progress") return;
      this.#queue.shift();
    }
    this.#queue.push(event);
  }

  _finish(error) {
    if (this.#closed) return;
    this.#closed = true;
    this.#error = error;
    for (const waiter of this.#waiters.splice(0)) {
      if (error) waiter.reject(error);
      else waiter.resolve({ value: undefined, done: true });
    }
  }

  async close() {
    await this._owner._unsubscribe(this.subscriptionId, this);
    this._finish(undefined);
  }

  async unsubscribe() {
    return this.close();
  }
}

export class Client {
  #child;
  #timeout;
  #waitTimeoutMs;
  #cacheCapacity;
  #nextId = 0n;
  #pending = new Map();
  #retiredIds = new Map();
  #finished = new Map();
  #waiters = new Map();
  #subscriptions = new Map();
  #carry = Buffer.alloc(0);
  #decoder = new TextDecoder("utf-8", { fatal: true });
  #error;
  #capabilities = new Set();
  #exited;
  #closing;

  constructor(child, timeout, { cacheCapacity = 128, waitTimeoutMs = DEFAULT_WAIT_TIMEOUT_MS } = {}) {
    this.#child = child;
    this.#timeout = timeout;
    this.#waitTimeoutMs = waitTimeoutMs;
    this.#cacheCapacity = Math.max(1, cacheCapacity);
    this.#exited = new Promise((resolve) => child.once("close", resolve));
    child.on("error", (error) => this.#fail(error));
    child.stdin.on("error", (error) => this.#fail(new DisconnectedError(`djg stdin error: ${error.message}`)));
    child.stdout.on("error", (error) => this.#fail(new DisconnectedError(`djg stdout error: ${error.message}`)));
    child.stdout.on("data", (chunk) => this.#onData(chunk));
    child.stdout.on("end", () => {
      if (this.#carry.length > 0) {
        this.#fail(new DisconnectedError("djg stdout closed with partial frame"));
      } else {
        this.#fail(new DisconnectedError("djg closed its stdout"));
      }
    });
    child.stdout.on("close", () => {
      if (!this.#error) this.#fail(new DisconnectedError("djg closed its stdout"));
    });
  }

  static async connect({
    workspace,
    executable = "djg",
    env,
    timeoutMs = 10_000,
    cacheCapacity = 128,
    waitTimeoutMs = DEFAULT_WAIT_TIMEOUT_MS,
  } = {}) {
    const child = spawnServer(executable, workspace, env);
    const client = new Client(child, timeoutMs, { cacheCapacity, waitTimeoutMs });
    try {
      const info = await client.#request("initialize", {
        protocol_version: { ...CLIENT_PROTOCOL_VERSION },
        client_name: "dajieguo-node",
      });
      if (
        info?.type !== "initialized" ||
        !info.protocol_version ||
        !supportsProtocolVersion(info.protocol_version, CLIENT_PROTOCOL_VERSION) ||
        !Array.isArray(info.capabilities)
      ) {
        throw new ProtocolError("unsupported djg client protocol");
      }
      client.#capabilities = new Set(info.capabilities);
      return client;
    } catch (error) {
      await client.close();
      throw error;
    }
  }

  static supportsProtocolVersion(host, required) {
    return supportsProtocolVersion(host, required);
  }

  get capabilities() {
    return new Set(this.#capabilities);
  }

  async ping(options = {}) {
    if (typeof options === "number") options = { timeoutMs: options };
    return (await this.#request("ping", undefined, options.timeoutMs)).pong;
  }

  createSession(workspace = ".") {
    return this.#request("session/create", { workspace });
  }

  async listSessions(limitOrOptions, cursor) {
    const page = await this.listSessionsPage(limitOrOptions, cursor);
    return page.sessions;
  }

  async listSessionsPage(limitOrOptions, cursor) {
    let options = {};
    if (typeof limitOrOptions === "number") options = { limit: limitOrOptions, cursor };
    else if (limitOrOptions && typeof limitOrOptions === "object") options = limitOrOptions;
    const params = {};
    if (options.limit !== undefined) params.limit = options.limit;
    if (options.cursor !== undefined) params.cursor = options.cursor;
    return this.#request("session/list", Object.keys(params).length ? params : undefined);
  }

  async *iterSessions({ limit = 100 } = {}) {
    let cursor;
    for (;;) {
      const page = await this.listSessionsPage({ limit, cursor });
      for (const session of page.sessions) yield session;
      if (!page.next_cursor) return;
      cursor = page.next_cursor;
    }
  }

  resumeSession(sessionId) {
    return this.#request("session/resume", { session_id: sessionId });
  }

  async startRun(sessionId, text, options = {}) {
    if (typeof options === "string") options = { idempotencyKey: options };
    const params = { session_id: sessionId, text };
    const key = options.idempotencyKey ?? options.idempotency_key;
    if (key !== undefined) params.idempotency_key = key;
    return (await this.#request("run/start", params, options.timeoutMs)).target;
  }

  async cancelRun(target, options = {}) {
    return (await this.#request("run/cancel", { target }, options.timeoutMs)).result;
  }

  async runStatus(targetOrRunId, options = {}) {
    if (typeof targetOrRunId === "string") {
      const params = { run_id: targetOrRunId };
      if (options.sessionId) params.session_id = options.sessionId;
      return this.#request(this.#statusMethod(), params, options.timeoutMs);
    }
    return this.#request(this.#statusMethod(), {
      session_id: targetOrRunId.root_session_id ?? targetOrRunId.session_id,
      run_id: targetOrRunId.run_id,
    }, options.timeoutMs);
  }

  async runResult(target, options = {}) {
    return this.#request("run/result", {
      session_id: target.root_session_id,
      run_id: target.run_id,
    }, options.timeoutMs);
  }

  #statusMethod() {
    if (this.#capabilities.has("run/status")) return "run/status";
    return "run/result";
  }

  async subscribeEvents(sessionIdOrOptions, maybeOptions = {}) {
    const options = typeof sessionIdOrOptions === "string"
      ? { ...maybeOptions, sessionId: sessionIdOrOptions }
      : { ...sessionIdOrOptions };
    const subId = globalThis.crypto?.randomUUID
      ? globalThis.crypto.randomUUID()
      : `${Date.now()}-${Math.random().toString(36).slice(2)}`;
    const sub = new EventSubscription(this, subId, options.sessionId, options.runId);
    this.#subscriptions.set(subId, sub);
    const params = { session_id: options.sessionId, subscription_id: subId };
    if (options.runId !== undefined) params.run_id = options.runId;
    try {
      const result = await this.#request("event/subscribe", params);
      if (result?.subscription_id && result.subscription_id !== subId) {
        this.#subscriptions.delete(subId);
        sub.subscriptionId = result.subscription_id;
        this.#subscriptions.set(result.subscription_id, sub);
      }
      return sub;
    } catch (error) {
      this.#subscriptions.delete(subId);
      sub._finish(undefined);
      throw error;
    }
  }

  async _unsubscribe(subId, sub) {
    if (this.#subscriptions.get(subId) === sub) this.#subscriptions.delete(subId);
    if (!this.#error && !this.#closing) {
      try {
        await this.#request("event/unsubscribe", { subscription_id: subId }, Math.min(this.#timeout, 5000));
      } catch {
        // 连接已断开时退订视为已完成。
      }
    }
  }

  #formatFinished(result, raiseOnFailure) {
    const copy = { ...result };
    if (raiseOnFailure && copy.status === "failed") {
      throw new TaskFailedError(-32010, "task_failed", `djg run failed: ${copy.run_id ?? ""}`, undefined, copy);
    }
    return copy;
  }

  async waitRun(target, options = {}) {
    if (typeof options === "number") options = { timeoutMs: options };
    const effectiveTimeout = options.timeoutMs ?? this.#waitTimeoutMs;
    const raiseOnFailure = options.raiseOnFailure === true;
    const deadline = Date.now() + effectiveTimeout;
    const key = runKey(target.root_session_id, target.run_id);
    const queryMethod = this.#capabilities.has("run/status")
      ? "run/status"
      : this.#capabilities.has("run/result") ? "run/result" : undefined;
    for (;;) {
      if (this.#finished.has(key)) return this.#formatFinished(this.#finished.get(key), raiseOnFailure);
      if (this.#error) throw this.#error;
      const remaining = deadline - Date.now();
      if (remaining <= 0) throw new TimeoutError("waiting for djg run timed out");
      if (queryMethod) {
        try {
          const status = await this.#request(
            queryMethod,
            { session_id: target.root_session_id, run_id: target.run_id },
            Math.max(Math.min(remaining, this.#timeout), 1),
          );
          if (status.status !== "running") {
            return this.#recordFinish(status, raiseOnFailure);
          }
        } catch (error) {
          if (error instanceof ResultExpiredError || error instanceof RunNotFoundError || error instanceof TaskFailedError) {
            throw error;
          }
          if (error instanceof TimeoutError && Date.now() >= deadline) {
            throw new TimeoutError("waiting for djg run timed out");
          }
          throw error;
        }
      }
      if (this.#finished.has(key)) continue;
      const waiters = this.#waiters.get(key) ?? new Set();
      this.#waiters.set(key, waiters);
      let wake;
      const eventPromise = new Promise((resolve) => {
        wake = resolve;
        waiters.add(wake);
      });
      let timer;
      try {
        if (!this.#finished.has(key)) {
          await Promise.race([
            eventPromise,
            new Promise((resolve) => {
              timer = setTimeout(resolve, Math.min(POLL_INTERVAL_MS, Math.max(remaining, 1)));
            }),
          ]);
        }
      } finally {
        clearTimeout(timer);
        waiters.delete(wake);
        if (waiters.size === 0) this.#waiters.delete(key);
      }
    }
  }

  close() {
    this.#closing ??= this.#shutdown();
    return this.#closing;
  }

  async #shutdown() {
    try {
      if (!this.#error) {
        await this.#request("shutdown", undefined, this.#timeout);
      }
    } catch {
      // 已断开或超时时直接走终止分支。
    }
    try {
      this.#child.stdin.end();
    } catch {
      // 忽略管道已关闭。
    }
    const exited = await this.#waitExited(Math.min(this.#timeout, 3000));
    if (!exited) {
      try {
        this.#child.kill();
      } catch {
        // 进程可能已退出。
      }
      await this.#waitExited(3000);
    }
    this.#fail(new DisconnectedError("djg closed"));
  }

  #waitExited(ms) {
    let timer;
    return Promise.race([
      this.#exited.then(() => true),
      new Promise((resolve) => {
        timer = setTimeout(() => resolve(false), ms);
      }),
    ]).finally(() => clearTimeout(timer));
  }

  async #request(method, params, timeoutMs) {
    if (this.#error) throw this.#error;
    if (this.#closing && method !== "shutdown") throw new DisconnectedError("djg closed");
    if (method !== "initialize" && method !== "shutdown" && !this.#capabilities.has(method)) {
      throw new RpcError(-32601, "not_supported", "djg does not advertise " + method);
    }
    const id = String(++this.#nextId);
    const envelope = { jsonrpc: "2.0", id, method };
    if (params !== undefined) envelope.params = params;
    const frame = JSON.stringify(envelope) + "\n";
    if (Buffer.byteLength(frame) > 1024 * 1024 + 1) throw new RangeError("djg request exceeds 1 MiB");
    const effectiveTimeout = timeoutMs ?? this.#timeout;
    let timer;
    try {
      return await new Promise((resolve, reject) => {
        this.#pending.set(id, { resolve, reject });
        timer = setTimeout(() => {
          if (!this.#pending.has(id)) return;
          this.#pending.delete(id);
          this.#retireId(id);
          reject(new TimeoutError(`djg request timed out: ${method}`));
        }, effectiveTimeout);
        this.#child.stdin.write(frame, "utf8", (error) => {
          if (error) {
            this.#fail(new DisconnectedError(`djg stdin write failed: ${error.message}`));
            reject(this.#error);
          }
        });
      });
    } finally {
      clearTimeout(timer);
      this.#pending.delete(id);
    }
  }

  #retireId(id) {
    this.#retiredIds.set(id, true);
    while (this.#retiredIds.size > RETIRED_CAP) {
      this.#retiredIds.delete(this.#retiredIds.keys().next().value);
    }
  }

  #onData(chunk) {
    if (this.#error || chunk.length === 0) return;
    try {
      const combined = this.#carry.length > 0 ? Buffer.concat([this.#carry, chunk]) : chunk;
      let start = 0;
      for (;;) {
        const nl = combined.indexOf(10, start);
        if (nl === -1) break;
        let end = nl;
        if (end > start && combined[end - 1] === 13) end -= 1;
        const lineBytes = combined.subarray(start, end);
        if (lineBytes.length > MAX_LINE_BYTES) throw new ProtocolError("djg response exceeds 8 MiB line limit");
        if (lineBytes.length > 0) this.#receiveLine(lineBytes);
        start = nl + 1;
        if (this.#error) return;
      }
      const tail = combined.subarray(start);
      if (tail.length > MAX_LINE_BYTES) throw new ProtocolError("djg response exceeds 8 MiB line limit");
      this.#carry = tail.length > 0 ? Buffer.from(tail) : Buffer.alloc(0);
    } catch (error) {
      this.#fail(error instanceof DjgError ? error : new ProtocolError(`invalid djg response: ${error.message}`));
      this.#killChild();
    }
  }

  #receiveLine(lineBytes) {
    let text;
    try {
      text = this.#decoder.decode(lineBytes);
    } catch {
      throw new ProtocolError("invalid UTF-8 in djg response");
    }
    let frame;
    try {
      frame = JSON.parse(text);
    } catch {
      throw new ProtocolError("invalid JSON from djg");
    }
    if (!frame || typeof frame !== "object" || Array.isArray(frame) || frame.jsonrpc !== "2.0") {
      throw new ProtocolError("invalid JSON-RPC envelope");
    }
    if (frame.method === "run/finished") {
      if (!frame.params || typeof frame.params !== "object") throw new ProtocolError("invalid run/finished params");
      this.#recordFinish(frame.params);
    } else if (frame.method === "session/event") {
      if (frame.params && typeof frame.params === "object") this.#deliverEvent(frame.params);
    } else if (!frame.method && "id" in frame) {
      const id = typeof frame.id === "string" ? frame.id : String(frame.id);
      const pending = this.#pending.get(id);
      if (!pending) {
        if (this.#retiredIds.has(id)) return;
        throw new ProtocolError(`unknown response id: ${id}`);
      }
      this.#pending.delete(id);
      if (frame.error) pending.reject(rpcErrorFromPayload(frame.error));
      else pending.resolve(frame.result);
    }
  }

  #deliverEvent(params) {
    if (typeof params.subscription_id === "string" && this.#subscriptions.has(params.subscription_id)) {
      this.#subscriptions.get(params.subscription_id)._push(params);
      return;
    }
    for (const sub of this.#subscriptions.values()) {
      if (sub.sessionId !== params.session_id && sub.sessionId !== "*") continue;
      if (sub.runId !== undefined && sub.runId !== params.run_id) continue;
      sub._push(params);
    }
  }

  #recordFinish(result, raiseOnFailure = false) {
    if (!result.run_id || !result.session_id || result.status === "running") {
      return this.#formatFinished(result, raiseOnFailure);
    }
    const key = runKey(result.session_id, result.run_id);
    this.#finished.delete(key);
    this.#finished.set(key, { ...result });
    while (this.#finished.size > this.#cacheCapacity) {
      this.#finished.delete(this.#finished.keys().next().value);
    }
    for (const wake of this.#waiters.get(key) ?? []) wake();
    return this.#formatFinished(result, raiseOnFailure);
  }

  #killChild() {
    try {
      this.#child.kill();
    } catch {
      // 忽略已退出进程。
    }
    try {
      this.#child.stdout.destroy();
    } catch {
      // 忽略流销毁失败。
    }
  }

  #fail(error) {
    if (this.#error) return;
    this.#error = error;
    for (const pending of this.#pending.values()) pending.reject(error);
    this.#pending.clear();
    for (const waiters of this.#waiters.values()) {
      for (const wake of waiters) wake();
    }
    for (const sub of this.#subscriptions.values()) sub._finish(error);
  }
}
