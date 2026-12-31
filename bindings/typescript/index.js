import { spawn } from "node:child_process";
import { createInterface } from "node:readline";

export class RpcError extends Error {
  constructor(code, clientCode, message) {
    super(message);
    this.name = "RpcError";
    this.code = code;
    this.clientCode = clientCode;
  }
}

function runKey(sessionId, runId) {
  return JSON.stringify([sessionId, runId]);
}

export class Client {
  #child;
  #timeout;
  #nextId = 0n;
  #pending = new Map();
  #finished = new Map();
  #waiters = new Map();
  #error;
  #capabilities = new Set();
  #exited;
  #closing;

  constructor(child, timeout) {
    this.#child = child;
    this.#timeout = timeout;
    this.#exited = new Promise((resolve) => child.once("close", resolve));
    child.on("error", (error) => this.#fail(error));
    child.stdin.on("error", (error) => this.#fail(error));
    child.stdout.on("error", (error) => this.#fail(error));
    const lines = createInterface({ input: child.stdout, crlfDelay: Infinity });
    lines.on("line", (line) => {
      if (this.#error || !line.trim()) return;
      try {
        this.#receive(JSON.parse(line));
      } catch {
        this.#fail(new Error("invalid djg JSON-RPC response"));
        child.kill();
      }
    });
    lines.on("close", () => this.#fail(new Error("djg closed its stdout")));
  }

  static async connect({ workspace, executable = "djg", env, timeoutMs = 10_000 }) {
    const child = spawn(executable, ["serve", "--stdio"], {
      cwd: workspace,
      env: env === undefined ? process.env : { ...process.env, ...env },
      stdio: ["pipe", "pipe", "inherit"],
      windowsHide: true,
    });
    const client = new Client(child, timeoutMs);
    try {
      const info = await client.#request("initialize", {
        protocol_version: { major: 1, minor: 0 },
        client_name: "dajieguo-node",
      });
      if (info.type !== "initialized" || info.protocol_version?.major !== 1 || !Array.isArray(info.capabilities)) {
        throw new Error("unsupported djg client protocol");
      }
      client.#capabilities = new Set(info.capabilities);
      return client;
    } catch (error) {
      await client.close();
      throw error;
    }
  }

  get capabilities() {
    return new Set(this.#capabilities);
  }

  async ping() {
    return (await this.#request("ping")).pong;
  }

  createSession(workspace = ".") {
    return this.#request("session/create", { workspace });
  }

  async listSessions() {
    return (await this.#request("session/list")).sessions;
  }

  resumeSession(sessionId) {
    return this.#request("session/resume", { session_id: sessionId });
  }

  async startRun(sessionId, text) {
    return (await this.#request("run/start", { session_id: sessionId, text })).target;
  }

  async cancelRun(target) {
    return (await this.#request("run/cancel", { target })).result;
  }

  async waitRun(target, { timeoutMs } = {}) {
    const key = runKey(target.root_session_id, target.run_id);
    if (this.#finished.has(key)) return { ...this.#finished.get(key) };
    if (this.#error) throw this.#error;
    const waiters = this.#waiters.get(key) ?? new Set();
    this.#waiters.set(key, waiters);
    let waiter;
    let timer;
    try {
      const result = await new Promise((resolve, reject) => {
        waiter = { resolve, reject };
        waiters.add(waiter);
        if (timeoutMs !== undefined) {
          timer = setTimeout(() => reject(new Error("waiting for djg run timed out")), timeoutMs);
        }
      });
      return { ...result };
    } finally {
      clearTimeout(timer);
      waiters.delete(waiter);
      if (waiters.size === 0) this.#waiters.delete(key);
    }
  }

  close() {
    this.#closing ??= this.#shutdown();
    return this.#closing;
  }

  async #shutdown() {
    let timer;
    try {
      await this.#request("shutdown");
      this.#child.stdin.end();
      await Promise.race([
        this.#exited,
        new Promise((_, reject) => {
          timer = setTimeout(() => reject(new Error("djg shutdown timed out")), this.#timeout);
        }),
      ]);
    } catch {
      this.#child.kill("SIGKILL");
      await this.#exited;
    } finally {
      clearTimeout(timer);
    }
  }

  async #request(method, params) {
    if (this.#error) throw this.#error;
    if (method !== "initialize" && method !== "shutdown" && !this.#capabilities.has(method)) {
      throw new RpcError(-32601, "not_supported", "djg does not advertise " + method);
    }
    const id = String(++this.#nextId);
    const frame = JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n";
    if (Buffer.byteLength(frame) > 1024 * 1024 + 1) throw new RangeError("djg request exceeds 1 MiB");
    let timer;
    try {
      return await new Promise((resolve, reject) => {
        this.#pending.set(id, { resolve, reject });
        timer = setTimeout(() => reject(new Error("djg request timed out")), this.#timeout);
        this.#child.stdin.write(frame, "utf8", (error) => {
          if (error) reject(error);
        });
      });
    } finally {
      clearTimeout(timer);
      this.#pending.delete(id);
    }
  }

  #receive(frame) {
    if (frame?.jsonrpc !== "2.0") throw new Error("invalid JSON-RPC envelope");
    if (frame.method === "run/finished" && frame.params?.run_id) {
      const result = frame.params;
      const key = runKey(result.session_id, result.run_id);
      this.#finished.delete(key);
      this.#finished.set(key, result);
      if (this.#finished.size > 128) this.#finished.delete(this.#finished.keys().next().value);
      for (const waiter of this.#waiters.get(key) ?? []) waiter.resolve(result);
    } else if ("id" in frame) {
      const pending = this.#pending.get(frame.id);
      if (!pending) return;
      if (frame.error) {
        pending.reject(new RpcError(frame.error.code, frame.error.data?.client_code, frame.error.message));
      } else {
        pending.resolve(frame.result);
      }
    }
  }

  #fail(error) {
    if (this.#error) return;
    this.#error = error;
    for (const pending of this.#pending.values()) pending.reject(error);
    for (const waiters of this.#waiters.values()) {
      for (const waiter of waiters) waiter.reject(error);
    }
  }
}
