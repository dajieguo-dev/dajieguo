import { spawn } from "node:child_process";
import { existsSync } from "node:fs";

export const MAX_LINE_BYTES = 8 * 1024 * 1024;
export const CLIENT_PROTOCOL_VERSION = Object.freeze({ major: 1, minor: 0 });
const POLL_INTERVAL_MS = 200;
const RETIRED_CAP = 1024;
const DEFAULT_WAIT_TIMEOUT_MS = 60_000;
const DEFAULT_TIMEOUT_MS = 10_000;
const DEFAULT_STARTUP_TIMEOUT_MS = 30_000;
const DEFAULT_INITIALIZE_TIMEOUT_MS = 30_000;
const STDERR_TAIL_BYTES = 64 * 1024;
export const MAX_SUBSCRIPTION_BUFFER = 512;
const MAX_SEEN_COMMITTED = 16_384;
const MAX_REPLAY_PAGE_SIZE = 1_000;
const U64_MAX_SEQ = "18446744073709551615";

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
      stdio: ["pipe", "pipe", "pipe"],
      windowsHide: true,
    });
  }
  return spawn(resolved, ["serve", "--stdio"], {
    cwd: workspace,
    env: env === undefined ? process.env : { ...process.env, ...env },
    stdio: ["pipe", "pipe", "pipe"],
    windowsHide: true,
  });
}

export function parseEventSeq(value) {
  if (typeof value === "bigint") return value >= 0n ? value : null;
  if (typeof value === "number") return Number.isInteger(value) && value >= 0 && Number.isSafeInteger(value) ? BigInt(value) : null;
  if (typeof value === "string" && /^\d+$/.test(value)) return BigInt(value);
  return null;
}

function seqString(value) {
  const parsed = parseEventSeq(value);
  if (parsed === null) throw new RangeError(`invalid seq: ${value}`);
  return parsed.toString();
}

function isTransientEvent(ev) {
  return ev.category === "delta" || ev.kind === "tool_progress";
}

function makeGapEvent(sessionId, subscriptionId, { skipped, reason, fromSeq, toSeq, afterSeq }, atFront = false) {
  const gap = {
    event: "event_gap",
    kind: "event_gap",
    category: "gap",
    session_id: sessionId,
    skipped: Math.max(0, Number(skipped) || 0),
    reason: reason || "server_gap",
  };
  if (subscriptionId != null) gap.subscription_id = subscriptionId;
  if (fromSeq != null) gap.from_seq = String(fromSeq);
  if (toSeq != null) gap.to_seq = String(toSeq);
  if (afterSeq != null) gap.after_seq = String(afterSeq);
  else if (fromSeq != null) gap.after_seq = (BigInt(fromSeq) > 0n ? BigInt(fromSeq) - 1n : 0n).toString();
  return gap;
}

export class EventSubscription {
  _items = [];
  _closed = false;
  _error;
  _seen = new Set();
  _seenOrder = [];
  _lastSeq = new Map();
  replay;

  constructor(owner, subscriptionId, sessionId, runId, maxBuffer = MAX_SUBSCRIPTION_BUFFER) {
    this._owner = owner;
    this.subscriptionId = subscriptionId;
    this.sessionId = sessionId;
    this.runId = runId;
    this._maxBuffer = Math.max(1, Number(maxBuffer) || MAX_SUBSCRIPTION_BUFFER);
  }

  [Symbol.asyncIterator]() {
    return this;
  }

  next() {
    if (this._items.length > 0) {
      return Promise.resolve({ value: this._items.shift(), done: false });
    }
    if (this._closed) {
      if (this._error) return Promise.reject(this._error);
      return Promise.resolve({ value: undefined, done: true });
    }
    return new Promise((resolve, reject) => this.#waiters.push({ resolve, reject }));
  }

  #waiters = [];

  return() {
    return this.close().then(() => ({ value: undefined, done: true }));
  }

  _rememberSeen(key) {
    this._seen.add(key);
    this._seenOrder.push(key);
    while (this._seenOrder.length > MAX_SEEN_COMMITTED) {
      this._seen.delete(this._seenOrder.shift());
    }
  }

  _queueGap(gap, atFront = false) {
    const idx = this._items.findIndex(
      (g) => g.category === "gap" && g.session_id === gap.session_id && g.reason === gap.reason,
    );
    const existing = idx >= 0 ? this._items[idx] : undefined;
    if (existing) {
      if (gap.from_seq != null) {
        const lo = BigInt(gap.from_seq);
        existing.from_seq = existing.from_seq != null && BigInt(existing.from_seq) < lo
          ? existing.from_seq
          : gap.from_seq;
      }
      if (gap.to_seq != null) {
        const hi = BigInt(gap.to_seq);
        existing.to_seq = existing.to_seq != null && BigInt(existing.to_seq) > hi ? existing.to_seq : gap.to_seq;
      }
      if (existing.from_seq != null) {
        const from = BigInt(existing.from_seq);
        existing.after_seq = (from > 0n ? from - 1n : 0n).toString();
      }
      existing.skipped += gap.skipped;
      if (atFront && idx !== 0) {
        this._items.splice(idx, 1);
        this._items.unshift(existing);
      }
      return;
    }
    if (atFront) this._items.unshift(gap);
    else this._items.push(gap);
    this._flush();
  }

  _dropFromItems(index, reason) {
    const removed = this._items.splice(index, 1)[0];
    if (!removed) return;
    const sid = String(removed.session_id ?? this.sessionId);
    const rseq = parseEventSeq(removed.seq);
    this._queueGap(makeGapEvent(sid, this.subscriptionId, {
      skipped: 1,
      reason,
      fromSeq: rseq === null ? undefined : rseq.toString(),
      toSeq: rseq === null ? undefined : rseq.toString(),
      afterSeq: rseq === null ? undefined : (rseq > 0n ? rseq - 1n : 0n).toString(),
    }), true);
  }

  _pushGap(params) {
    const sid = typeof params.session_id === "string" && params.session_id
      ? params.session_id
      : (this.sessionId !== "*" ? this.session_id ?? this.sessionId : "");
    const fromSeq = parseEventSeq(params.from_seq);
    const toSeq = parseEventSeq(params.to_seq);
    const afterSeq = parseEventSeq(params.after_seq);
    this._queueGap(makeGapEvent(sid, this.subscriptionId, {
      skipped: Number(params.skipped) || 0,
      reason: typeof params.reason === "string" ? params.reason : "server_gap",
      fromSeq: fromSeq === null ? undefined : fromSeq.toString(),
      toSeq: toSeq === null ? undefined : toSeq.toString(),
      afterSeq: afterSeq === null ? undefined : afterSeq.toString(),
    }));
    if (toSeq !== null && sid) {
      const prev = this._lastSeq.get(sid);
      this._lastSeq.set(sid, prev !== undefined && prev > toSeq ? prev : toSeq);
    }
    this._flush();
  }

  _push(event) {
    if (this._closed) return;
    if (event.event === "event_gap" || event.category === "gap") {
      this._pushGap(event);
      return;
    }
    const seq = parseEventSeq(event.seq);
    if (seq !== null) {
      const sid = String(event.session_id ?? this.sessionId);
      const key = JSON.stringify([sid, seq.toString()]);
      if (this._seen.has(key)) return;
      this._rememberSeen(key);
      const last = this._lastSeq.get(sid);
      if (last !== undefined && seq > last + 1n) {
        this._queueGap(makeGapEvent(sid, this.subscriptionId, {
          skipped: Number(seq - last - 1n),
          reason: "sequence_gap",
          fromSeq: (last + 1n).toString(),
          toSeq: (seq - 1n).toString(),
          afterSeq: last.toString(),
        }));
      }
      this._lastSeq.set(sid, last === undefined || seq > last ? seq : last);
    } else if (isTransientEvent(event) && this._items.filter((item) => item.category !== "gap").length >= this._maxBuffer) {
      const sid = String(event.session_id ?? this.sessionId);
      this._queueGap(makeGapEvent(sid, this.subscriptionId, { skipped: 1, reason: "transient_overflow" }));
      return;
    }
    const nonGapCount = this._items.filter((item) => item.category !== "gap").length;
    if (nonGapCount >= this._maxBuffer) {
      const transientIdx = this._items.findIndex(isTransientEvent);
      const committedIdx = this._items.findIndex((item) => item.category !== "gap");
      this._dropFromItems(transientIdx >= 0 ? transientIdx : Math.max(0, committedIdx), "local_buffer_overflow");
    }
    this._items.push(event);
    this._flush();
  }

  _flush() {
    while (this.#waiters.length > 0 && this._items.length > 0) {
      const value = this._items.shift();
      const waiter = this.#waiters.shift();
      waiter.resolve({ value, done: false });
    }
  }

  _finish(error) {
    if (this._closed) return;
    this._closed = true;
    this._error = error;
    for (const waiter of this.#waiters.splice(0)) {
      if (error) waiter.reject(error);
      else waiter.resolve({ value: undefined, done: true });
    }
  }

  async close() {
    if (this._closed) {
      this._finish(undefined);
      return;
    }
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
  #replayCollectors = new Map();
  #carry = Buffer.alloc(0);
  #decoder = new TextDecoder("utf-8", { fatal: true });
  #error;
  #capabilities = new Set();
  #exited;
  #exitCode;
  #stderrTail = Buffer.alloc(0);
  #spawned;
  #closing;

  constructor(child, timeout, { cacheCapacity = 128, waitTimeoutMs = DEFAULT_WAIT_TIMEOUT_MS } = {}) {
    this.#child = child;
    this.#timeout = timeout;
    this.#waitTimeoutMs = waitTimeoutMs;
    this.#cacheCapacity = Math.max(1, cacheCapacity);
    this.#spawned = new Promise((resolve) => {
      let settled = false;
      child.once("spawn", () => { settled = true; resolve(null); });
      child.once("error", (error) => { if (!settled) { settled = true; resolve(error); } });
      child.once("exit", (code) => {
        if (!settled) { settled = true; resolve(new Error(`djg exited before spawn (code=${code})`)); }
      });
    });
    this.#exited = new Promise((resolve) => child.once("close", (code) => {
      this.#exitCode = code;
      resolve(code);
    }));
    child.stderr?.on("data", (chunk) => {
      const buf = Buffer.from(chunk);
      this.#stderrTail = this.#stderrTail.length > 0 ? Buffer.concat([this.#stderrTail, buf]) : buf;
      if (this.#stderrTail.length > STDERR_TAIL_BYTES) {
        this.#stderrTail = this.#stderrTail.subarray(this.#stderrTail.length - STDERR_TAIL_BYTES);
      }
    });
    child.on("error", (error) => this.#fail(new DisconnectedError(`djg process error: ${error.message}`)));
    child.stdin.on("error", (error) => this.#fail(new DisconnectedError(`djg stdin error: ${error.message}`)));
    child.stdout.on("error", (error) => this.#fail(new DisconnectedError(`djg stdout error: ${error.message}`)));
    child.stdout.on("data", (chunk) => this.#onData(chunk));
    child.stdout.on("end", () => {
      const partial = this.#carry.length > 0;
      setTimeout(() => {
        if (this.#error) return;
        const base = partial ? "djg stdout closed with partial frame" : "djg closed its stdout";
        this.#fail(new DisconnectedError(`${base} (stderr_tail=${this.#stderrText()})`));
      }, 35);
    });
    child.stdout.on("close", () => {
      setTimeout(() => {
        if (this.#error) return;
        const base = this.#carry.length > 0 ? "djg stdout closed with partial frame" : "djg closed its stdout";
        this.#fail(new DisconnectedError(`${base} (stderr_tail=${this.#stderrText()})`));
      }, 30);
    });
  }

  static async connect(options = {}) {
    const workspace = options.workspace;
    const executable = options.executable ?? "djg";
    const env = options.env;
    const timeoutMs = options.timeoutMs ?? DEFAULT_TIMEOUT_MS;
    const startupTimeoutMs = options.startupTimeoutMs ?? DEFAULT_STARTUP_TIMEOUT_MS;
    const initializeTimeoutMs = options.initializeTimeoutMs ?? DEFAULT_INITIALIZE_TIMEOUT_MS;
    const cacheCapacity = options.cacheCapacity ?? 128;
    const waitTimeoutMs = options.waitTimeoutMs ?? DEFAULT_WAIT_TIMEOUT_MS;
    const child = spawnServer(executable, workspace, env);
    const client = new Client(child, timeoutMs, { cacheCapacity, waitTimeoutMs });
    try {
      await client.#waitSpawn(startupTimeoutMs);
      const info = await client.#request("initialize", {
        protocol_version: { ...CLIENT_PROTOCOL_VERSION },
        client_name: "dajieguo-node",
      }, initializeTimeoutMs, "initialize");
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

  async #waitSpawn(budgetMs) {
    let timer;
    const started = Date.now();
    try {
      const outcome = await Promise.race([
        this.#spawned,
        new Promise((resolve) => {
          timer = setTimeout(() => resolve(this.#timeoutError("startup", undefined, budgetMs, Date.now() - started, started)), budgetMs);
        }),
      ]);
      if (outcome instanceof TimeoutError) throw outcome;
      if (outcome) {
        const err = new DisconnectedError(`djg subprocess startup failed: ${outcome.message}; stderr_tail=${this.#stderrText()}`);
        if (outcome.code) err.code = outcome.code;
        err.cause = outcome;
        throw err;
      }
    } catch (error) {
      if (error instanceof DjgError) throw error;
      throw new DisconnectedError(`djg subprocess startup failed: ${error?.message ?? error}; stderr_tail=${this.#stderrText()}`);
    } finally {
      clearTimeout(timer);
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

  async resolveApproval(params, options = {}) {
    let decision = params.decision ?? "allow_once";
    if (decision === "deny") decision = { deny: { feedback: params.feedback ?? null } };
    const wire = {
      interaction_id: params.interactionId ?? params.interaction_id,
      call_id: params.callId ?? params.call_id,
      root_session_id: params.rootSessionId ?? params.root_session_id,
      policy_revision: String(params.policyRevision ?? params.policy_revision),
      decision,
    };
    return (await this.#request("approval/resolve", wire, options.timeoutMs)).result;
  }

  async resolveQuestion(params, options = {}) {
    const wire = {
      interaction_id: params.interactionId ?? params.interaction_id,
      call_id: params.callId ?? params.call_id,
      root_session_id: params.rootSessionId ?? params.root_session_id,
      answers: params.answers ?? null,
    };
    return (await this.#request("question/resolve", wire, options.timeoutMs)).result;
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
    const sub = new EventSubscription(this, subId, options.sessionId, options.runId, options.maxBuffer);
    const afterRaw = options.afterSeq ?? options.after_seq;
    const params = { session_id: options.sessionId, subscription_id: subId };
    if (options.runId !== undefined) params.run_id = options.runId;
    if (afterRaw !== undefined && afterRaw !== null) {
      const afterText = seqString(afterRaw);
      params.after_seq = afterText;
      if (options.sessionId !== "*") sub._lastSeq.set(options.sessionId, BigInt(afterText));
    }
    if (options.replayLimit !== undefined) {
      params.replay_limit = Math.max(1, Math.min(Number(options.replayLimit) || 100, MAX_REPLAY_PAGE_SIZE));
    }
    this.#subscriptions.set(subId, sub);
    try {
      const result = await this.#request("event/subscribe", params);
      sub.replay = result?.replay;
      if ((afterRaw === undefined || afterRaw === null) && options.sessionId !== "*" && !sub._lastSeq.has(options.sessionId)) {
        const wm = parseEventSeq(result?.watermark_seq);
        if (wm !== null) sub._lastSeq.set(options.sessionId, wm);
      }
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

  async readEventsPage(sessionId, options = {}) {
    if (!sessionId || sessionId === "*") throw new RangeError("readEvents requires a specific sessionId");
    const rawAfter = options.afterSeq ?? options.after_seq ?? options.cursor ?? "0";
    const afterText = seqString(rawAfter);
    const untilRaw = options.untilSeq ?? options.until_seq;
    const untilText = untilRaw !== undefined && untilRaw !== null ? seqString(untilRaw) : U64_MAX_SEQ;
    const pageLimit = Math.max(1, Math.min(Number(options.limit ?? 200) || 200, MAX_REPLAY_PAGE_SIZE));
    const subId = `replay-${globalThis.crypto?.randomUUID ? globalThis.crypto.randomUUID() : `${Date.now()}-${Math.random().toString(36).slice(2)}`}`;
    const collector = { events: [] };
    this.#replayCollectors.set(subId, collector);
    const params = {
      session_id: sessionId,
      subscription_id: subId,
      after_seq: afterText,
      replay_until_seq: untilText,
      replay_limit: pageLimit,
    };
    if (options.runId !== undefined && options.runId !== null) params.run_id = options.runId;
    const budgetMs = options.timeoutMs ?? this.#timeout;
    const started = Date.now();
    const deadline = started + Math.max(0, budgetMs);
    try {
      const result = await this.#request("event/subscribe", params, budgetMs);
      const window = result?.replay ?? {};
      const expected = Number(window.count ?? 0);
      while (collector.events.length < expected) {
        if (this.#error) throw this.#error;
        const remaining = deadline - Date.now();
        if (remaining <= 0) throw this.#timeoutError("request", "event/subscribe", budgetMs, Date.now() - started, started);
        await new Promise((resolve) => setTimeout(resolve, Math.min(10, remaining)));
      }
      const events = [];
      const seen = new Set();
      for (const ev of collector.events.slice(0, expected)) {
        const seq = parseEventSeq(ev.seq);
        const key = JSON.stringify([String(ev.session_id ?? sessionId), seq?.toString() ?? ""]);
        if (seq !== null && seen.has(key)) continue;
        if (seq !== null) seen.add(key);
        events.push(ev);
      }
      return {
        events,
        count: events.length,
        next_after_seq: window.next_after_seq ?? null,
        watermark_seq: result?.watermark_seq,
        first_seq: window.first_seq ?? null,
        truncated: Boolean(window.truncated),
      };
    } finally {
      this.#replayCollectors.delete(subId);
    }
  }

  async readEvents(sessionId, options = {}) {
    const rawAfter = options.afterSeq ?? options.after_seq ?? options.cursor ?? "0";
    let cursor = seqString(rawAfter);
    const maxPages = options.maxPages ?? options.max_pages ?? null;
    const out = [];
    const seen = new Set();
    let pages = 0;
    for (;;) {
      const page = await this.readEventsPage(sessionId, { ...options, afterSeq: cursor, cursor: undefined });
      for (const ev of page.events) {
        const seq = parseEventSeq(ev.seq);
        const key = JSON.stringify([String(ev.session_id ?? sessionId), seq?.toString() ?? ""]);
        if (seq !== null && seen.has(key)) continue;
        if (seq !== null) seen.add(key);
        out.push(ev);
      }
      pages += 1;
      const next = page.next_after_seq;
      if (!next || String(next) === cursor || (maxPages !== null && pages >= maxPages)) break;
      cursor = seqString(next);
    }
    return out;
  }

  async getTerminal(targetOrRunId, options = {}) {
    if (typeof options === "number") options = { timeoutMs: options };
    let params;
    if (typeof targetOrRunId === "string") {
      params = { run_id: targetOrRunId };
      if (options.sessionId !== undefined) params.session_id = options.sessionId;
      if (options.session_id !== undefined) params.session_id = options.session_id;
    } else {
      params = {
        session_id: targetOrRunId.root_session_id ?? targetOrRunId.session_id,
        run_id: targetOrRunId.run_id,
      };
    }
    const result = await this.#request(this.#statusMethod(), params, options.timeoutMs);
    if (!result || result.status === "running") return null;
    return this.#recordFinish(result);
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

  #stderrText() {
    return this.#stderrTail.toString("utf8").slice(-2000);
  }

  #timeoutError(phase, method, budgetMs, waitedMs, _started) {
    const exited = this.#exitCode !== undefined || this.#child.exitCode !== null;
    const exitText = exited ? `true(returncode=${this.#exitCode ?? this.#child.exitCode})` : "false";
    const label = phase === "initialize"
      ? "djg initialize handshake timed out"
      : phase === "startup" ? "djg startup timed out" : "djg request timed out";
    const methodPart = method ? ` method=${method}` : "";
    const message = `${label}: phase=${phase}${methodPart} waited=${(waitedMs / 1000).toFixed(3)}s budget=${(budgetMs / 1000).toFixed(3)}s child_exited=${exitText} stderr_tail=${JSON.stringify(this.#stderrText())}`;
    const err = new TimeoutError(message);
    Object.assign(err, {
      phase,
      method,
      waitedMs,
      budgetMs,
      childExited: exited,
      stderrTail: this.#stderrText(),
    });
    return err;
  }

  async #request(method, params, timeoutMs, phase) {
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
    const actualPhase = method === "initialize" ? "initialize" : (phase ?? "request");
    const started = Date.now();
    let timer;
    try {
      return await new Promise((resolve, reject) => {
        this.#pending.set(id, { resolve, reject });
        timer = setTimeout(() => {
          if (!this.#pending.has(id)) return;
          this.#pending.delete(id);
          this.#retireId(id);
          reject(this.#timeoutError(actualPhase, method, effectiveTimeout, Date.now() - started, started));
        }, Math.max(0, effectiveTimeout));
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
    } else if (frame.method === "event/gap") {
      if (!frame.params || typeof frame.params !== "object") throw new ProtocolError("invalid event/gap params");
      this.#deliverGap(frame.params);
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

  #deliverGap(params) {
    for (const sub of this.#subscriptions.values()) {
      if (params.subscription_id && params.subscription_id !== sub.subscriptionId) continue;
      if (params.session_id && sub.sessionId !== params.session_id && sub.sessionId !== "*") continue;
      sub._pushGap(params);
    }
  }

  #deliverEvent(params) {
    if (typeof params.subscription_id === "string" && this.#replayCollectors.has(params.subscription_id)) {
      this.#replayCollectors.get(params.subscription_id).events.push(params);
      return;
    }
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
