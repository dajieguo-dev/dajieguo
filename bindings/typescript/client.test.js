import assert from "node:assert/strict";
import { chmod, copyFile, mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import {
  CLIENT_PROTOCOL_VERSION,
  Client,
  DisconnectedError,
  ProtocolError,
  ResultExpiredError,
  RpcError,
  RunNotFoundError,
  TaskFailedError,
  TimeoutError,
  supportsProtocolVersion,
} from "./index.js";

const HERE = dirname(fileURLToPath(import.meta.url));
const FIXTURES = resolve(HERE, "../fixtures");
const PRICE_TOML = `
[[billing.prices]]
provider_id = "fixture"
model_id = "fixture"
currency = "USD"
input = 1000000
cache_read = 100000
cache_write = 1000000
output = 2000000
`;

function pythonCommand() {
  if (process.env.PYTHON) return process.env.PYTHON;
  return process.platform === "win32" ? "python" : "python3";
}

async function fakeLauncher(dir) {
  const py = pythonCommand();
  if (process.platform === "win32") {
    const safeDir = await mkdtemp(join(tmpdir(), "djg_fake_"));
    const script = join(safeDir, "fake_stdio_server.py");
    await copyFile(join(FIXTURES, "fake_stdio_server.py"), script);
    const p = join(safeDir, "fake-djg.cmd");
    await writeFile(p, `@echo off\r\n"${py}" "${script}" %*\r\n`, "utf8");
    return p;
  }
  const script = join(dir, "fake_stdio_server.py");
  await copyFile(join(FIXTURES, "fake_stdio_server.py"), script);
  const p = join(dir, "fake-djg");
  await writeFile(p, `#!/bin/sh\nexec "${py}" "${script}" "$@"\n`, "utf8");
  await chmod(p, 0o755);
  return p;
}

async function withTemp(t, fn) {
  const dir = await mkdtemp(join(tmpdir(), "djg node test 中文 "));
  try {
    return await fn(dir);
  } finally {
    await rm(dir, { recursive: true, force: true, maxRetries: 20, retryDelay: 150 });
  }
}

function modelConfigOrSkip(t) {
  const config = process.env.DJG_TEST_CONFIG;
  if (!config) {
    t.skip("requires DJG_TEST_CONFIG loopback model");
    return null;
  }
  const m = /base_url\s*=\s*"http:\/\/127\.0\.0\.1:(\d+)\/v1"/.exec(config);
  return { config, port: m ? Number(m[1]) : 0 };
}

async function modelCount(port, marker) {
  const res = await fetch(`http://127.0.0.1:${port}/__count?marker=${encodeURIComponent(marker)}`);
  return (await res.json()).count;
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

test("shared fixtures and version cases (D08)", async () => {
  const samples = JSON.parse(await readFile(join(FIXTURES, "sdk_protocol_samples.json"), "utf8"));
  const h = samples.historical;
  const exp = samples.expect;
  assert.equal(h.session_summary.session_id, exp.session_id);
  assert.equal(h.session_summary.title, exp.title);
  assert.equal(h.session_summary.last_seq, exp.last_seq);
  assert.equal(h.run_finished.status, exp.finished_status);
  assert.equal(h.run_finished.text, exp.finished_text);
  assert.equal(h.run_finished_with_usage.request_count, exp.usage_request_count);
  assert.equal(h.run_finished_with_usage.total_tokens, exp.usage_total_tokens);
  assert.ok(Math.abs(h.run_finished_with_usage.cost - exp.usage_cost) < 1e-12);
  assert.ok(exp.idempotency_wire_key in h.run_start_idempotent.params);
  assert.ok(!("idempotency_key" in h.run_start_legacy.params));

  const versions = JSON.parse(await readFile(join(FIXTURES, "sdk_version_cases.json"), "utf8"));
  assert.deepEqual(versions.client_version, CLIENT_PROTOCOL_VERSION);
  for (const c of versions.cases) {
    assert.equal(supportsProtocolVersion(c.host, c.required), c.supported);
    assert.equal(Client.supportsProtocolVersion(c.host, c.required), c.supported);
  }

  const errs = JSON.parse(await readFile(join(FIXTURES, "sdk_error_cases.json"), "utf8"));
  const mod = { TimeoutError, DisconnectedError, ProtocolError, TaskFailedError, ResultExpiredError };
  for (const [name, category] of Object.entries(errs.local_classes)) {
    const inst = new mod[name]("m");
    assert.equal(inst.category, category);
    assert.ok("code" in inst);
  }
});

test("real djg subprocess", { skip: !process.env.DJG_BIN, timeout: 30_000 }, async () => {
  await withTemp("root", async (workspace) => {
    const home = join(workspace, "data");
    const config = process.env.DJG_TEST_CONFIG;
    if (config) {
      await mkdir(home);
      await writeFile(join(home, "config.toml"), config);
    }
    const client = await Client.connect({
      workspace, executable: resolve(process.env.DJG_BIN), env: { DAJIEGUO_HOME: home },
    });
    try {
      assert.equal(await client.ping(), true);
      assert.ok(client.capabilities.has("run/cancel"));
      assert.ok(client.capabilities.has("run/status"));
      assert.deepEqual(await client.listSessions(), []);
      await assert.rejects(client.createSession(".."), (e) => e instanceof RpcError && e.clientCode === "unauthorized");
      const sessions = await Promise.all([client.createSession(), client.createSession()]);
      assert.equal((await client.listSessions()).length, 2);
      assert.equal((await client.resumeSession(sessions[0].session_id)).session_id, sessions[0].session_id);
      const targets = await Promise.all(sessions.map((s) => client.startRun(s.session_id, "offline")));
      const results = await Promise.all(targets.map((t) => client.waitRun(t, { timeoutMs: 5000 })));
      for (const [i, target] of targets.entries()) {
        assert.match(target.expected_revision, /^\d+$/);
        assert.equal(results[i].run_id, target.run_id);
        assert.equal(results[i].session_id, target.root_session_id);
        assert.equal(results[i].status, config ? "done" : "failed");
        if (config) assert.equal(results[i].text, "loopback reply");
        if (!config) {
          await assert.rejects(
            client.waitRun(target, { raiseOnFailure: true }),
            (e) => e instanceof TaskFailedError && e.result.run_id === target.run_id,
          );
        }
        assert.equal(await client.cancelRun(target), "already_done");
        assert.deepEqual(await client.waitRun(target), results[i]);
      }
      if (config) {
        const session = await client.createSession();
        const target = await client.startRun(session.session_id, "hold");
        await assert.rejects(client.waitRun(target, { timeoutMs: 10 }), TimeoutError);
        assert.equal(await client.cancelRun(target), "accepted");
        assert.equal((await client.waitRun(target, { timeoutMs: 5000 })).status, "interrupted");
      }
    } finally {
      await client.close();
    }
    await assert.rejects(client.ping(), (e) => e instanceof DisconnectedError && /djg closed/.test(e.message));
  });
});

test("cache capacity eviction and server result_expired/run_not_found (item 4)", { skip: !process.env.DJG_BIN, timeout: 90_000 }, async (t) => {
  await withTemp("evict", async (root) => {
    const home = join(root, "data");
    await mkdir(home);
    const config = process.env.DJG_TEST_CONFIG || "";
    await writeFile(join(home, "config.toml"), config);
    const exe = resolve(process.env.DJG_BIN);
    const client = await Client.connect({
      workspace: root, executable: exe, env: { DAJIEGUO_HOME: home }, cacheCapacity: 8, waitTimeoutMs: 15_000,
    });
    try {
      const sid = (await client.createSession()).session_id;
      const targets = [];
      for (let i = 0; i < 135; i++) {
        const target = await client.startRun(sid, `echo:r-${i}-ts`);
        const res = await client.waitRun(target);
        assert.equal(res.status, config ? "done" : "failed");
        targets.push(target);
      }
      // 本地缓存只有 8 条，更早的运行必须从服务端 run/status 取回正确结果。
      for (const idx of [0, 1, 63, 127, 134]) {
        const got = await client.waitRun(targets[idx]);
        assert.equal(got.run_id, targets[idx].run_id);
        assert.equal(got.status, config ? "done" : "failed");
        if (config) {
          assert.equal(got.text, `r-${idx}-ts`);
          assert.equal(got.request_count, 1);
          assert.equal(got.input_tokens, 12);
          assert.equal(got.output_tokens, 3);
          assert.equal(got.total_tokens, 15);
        }
      }
      const viaStatus = await client.runStatus(targets[2]);
      assert.equal(viaStatus.run_id, targets[2].run_id);
      const viaResult = await client.runResult(targets[2]);
      assert.equal(viaResult.run_id, targets[2].run_id);
      const t0 = Date.now();
      await assert.rejects(
        client.waitRun({ root_session_id: sid, run_id: "missing-run-id", expected_revision: "1" }, { timeoutMs: 5000 }),
        RunNotFoundError,
      );
      assert.ok(Date.now() - t0 < 3000);
    } finally {
      await client.close();
    }

    const home2 = join(root, "data2");
    await mkdir(home2);
    await writeFile(join(home2, "config.toml"), config);
    const small = await Client.connect({
      workspace: root, executable: exe,
      env: { DAJIEGUO_HOME: home2, DJG_SERVE_RESULT_CAPACITY: "16" }, cacheCapacity: 8,
    });
    try {
      const sid = (await small.createSession()).session_id;
      let first;
      let last;
      for (let i = 0; i < 24; i++) {
        const target = await small.startRun(sid, "echo:small");
        await small.waitRun(target);
        first ??= target;
        last = target;
      }
      await assert.rejects(
        small.waitRun(first, { timeoutMs: 5000 }),
        (e) => e instanceof ResultExpiredError && e.clientCode === "result_expired" && e.category === "result_expired",
      );
      assert.equal((await small.waitRun(last)).run_id, last.run_id);
    } finally {
      await small.close();
    }
  });
});

test("idempotency timeout retry runs model once and pagination (D04, D06)", { skip: !process.env.DJG_BIN, timeout: 40_000 }, async (t) => {
  const mc = modelConfigOrSkip(t);
  if (!mc) return;
  await withTemp("idem", async (root) => {
    const home = join(root, "data");
    await mkdir(home);
    await writeFile(join(home, "config.toml"), mc.config);
    const client = await Client.connect({
      workspace: root, executable: resolve(process.env.DJG_BIN), env: { DAJIEGUO_HOME: home },
    });
    try {
      const sid = (await client.createSession()).session_id;
      const token = Math.random().toString(36).slice(2);
      const prompt = `echo:once-${token}`;
      const key = `idem-${token}`;
      // 尽力触发一次短超时（若本地响应快于 1ms 则未超时也不影响后续去重验证）。
      try {
        await client.startRun(sid, prompt, { idempotencyKey: key, timeoutMs: 1 });
      } catch (e) {
        assert.ok(e instanceof TimeoutError);
      }
      await sleep(150);
      const retried = await client.startRun(sid, prompt, { idempotencyKey: key, timeoutMs: 5000 });
      const concurrent = await Promise.all(
        Array.from({ length: 5 }, () => client.startRun(sid, prompt, { idempotencyKey: key, timeoutMs: 5000 })),
      );
      for (const c of concurrent) assert.equal(c.run_id, retried.run_id);
      const result = await client.waitRun(retried);
      assert.equal(result.text, `once-${token}`);
      await sleep(100);
      assert.equal(await modelCount(mc.port, token), 1);
      await assert.rejects(
        client.startRun(sid, "different text", { idempotencyKey: key }),
        (e) => e instanceof RpcError && e.clientCode === "invalid_request",
      );

      for (let i = 0; i < 10; i++) await client.createSession();
      const all = await client.listSessions();
      assert.equal(all.length, 11);
      const legacy = await client.listSessionsPage();
      assert.equal(legacy.sessions.length, 11);
      assert.equal(legacy.next_cursor, undefined);
      const ids = [];
      let cursor;
      do {
        const page = await client.listSessionsPage({ limit: 3, cursor });
        ids.push(...page.sessions.map((s) => s.session_id));
        cursor = page.next_cursor;
      } while (cursor);
      assert.equal(ids.length, 11);
      assert.deepEqual(new Set(ids), new Set(all.map((s) => s.session_id)));
      const iterIds = [];
      for await (const s of client.iterSessions({ limit: 4 })) iterIds.push(s.session_id);
      assert.deepEqual(new Set(iterIds), new Set(ids));
      assert.equal((await client.listSessions(4)).length, 4);
    } finally {
      await client.close();
    }
  });
});

test("streaming deltas and result plus D09 usage/cost (D05, D09)", { skip: !process.env.DJG_BIN, timeout: 30_000 }, async (t) => {
  const mc = modelConfigOrSkip(t);
  if (!mc) return;
  await withTemp("stream", async (root) => {
    const home = join(root, "data");
    await mkdir(home);
    await writeFile(join(home, "config.toml"), mc.config + PRICE_TOML);
    const client = await Client.connect({
      workspace: root, executable: resolve(process.env.DJG_BIN), env: { DAJIEGUO_HOME: home },
    });
    try {
      const sid = (await client.createSession()).session_id;
      const otherSid = (await client.createSession()).session_id;
      const sub = await client.subscribeEvents({ sessionId: sid });
      const expectedText = "中文流式 delta 拼接测试";
      const target = await client.startRun(sid, "echo:" + expectedText);
      let joined = "";
      let sawResult = null;
      const deadline = Date.now() + 10_000;
      while (Date.now() < deadline) {
        const ev = await sub.next();
        if (ev.done) break;
        if (ev.value.category === "delta") joined += ev.value.delta;
        if (ev.value.category === "result" && ev.value.run_id === target.run_id) {
          sawResult = ev.value;
          break;
        }
      }
      assert.equal(joined, expectedText);
      assert.ok(sawResult);
      assert.equal(sawResult.request_count, 1);
      assert.equal(sawResult.input_tokens, 12);
      assert.equal(sawResult.output_tokens, 3);
      assert.equal(sawResult.total_tokens, 15);
      assert.ok(Math.abs(sawResult.cost - 0.000018) < 1e-9);
      assert.equal(sawResult.currency, "USD");
      await sub.close();
      await sub.close();

      // 会话过滤：另一个会话的事件不会进入本订阅。
      const subOther = await client.subscribeEvents(sid, { runId: undefined });
      const subB = await client.subscribeEvents(otherSid);
      await client.startRun(sid, "echo:noisy-other-session");
      const targetB = await client.startRun(otherSid, "echo:for-b-only");
      for (;;) {
        const ev = await subB.next();
        if (ev.done) break;
        assert.equal(ev.value.session_id, otherSid);
        if (ev.value.category === "result" && ev.value.run_id === targetB.run_id) break;
      }
      await Promise.all([subOther.close(), subB.close()]);
    } finally {
      await client.close();
    }
  });
});

test("shared error fixtures via fake subprocess (D03, D08)", async () => {
  await withTemp("errfix", async (dir) => {
    const launcher = await fakeLauncher(dir);
    const fixture = JSON.parse(await readFile(join(FIXTURES, "sdk_error_cases.json"), "utf8"));
    for (const c of fixture.cases) {
      const client = await Client.connect({
        workspace: dir, executable: launcher, timeoutMs: 5000,
        env: { FAKE_MODE: "error_rpc", FAKE_ERROR_JSON: JSON.stringify(c.error) },
      });
      await assert.rejects(client.ping(), (e) => {
        assert.equal(e.name, c.expected_class);
        assert.equal(e.category, c.expected_category);
        assert.equal(e.code, c.rpc_code);
        assert.equal(e.clientCode, c.client_code);
        if (c.data_detail) assert.equal(e.data.detail, c.data_detail);
        return true;
      });
      await client.close();
    }
  });
});

test("timeout retry reuses same idempotency_key over wire (D04)", { timeout: 20_000 }, async () => {
  await withTemp("slow-idem", async (dir) => {
    const launcher = await fakeLauncher(dir);
    const logPath = join(dir, "starts.log");
    const client = await Client.connect({
      workspace: dir, executable: launcher, timeoutMs: 3000,
      env: { FAKE_MODE: "dedup_slow", FAKE_LOG: logPath },
    });
    try {
      await assert.rejects(client.startRun("s-1", "hello", { idempotencyKey: "key-A", timeoutMs: 60 }), TimeoutError);
      await sleep(400);
      const first = await client.startRun("s-1", "hello", { idempotencyKey: "key-A", timeoutMs: 2000 });
      const batch = await Promise.all(
        Array.from({ length: 4 }, () => client.startRun("s-1", "hello", { idempotencyKey: "key-A", timeoutMs: 2000 })),
      );
      for (const b of batch) assert.equal(b.run_id, first.run_id);
      await sleep(150);
      const lines = (await readFile(logPath, "utf8")).trim().split("\n").map((l) => JSON.parse(l));
      assert.ok(lines.length >= 2, "first timed-out request and retry both reached server");
      assert.ok(lines.every((l) => l.idempotency_key === "key-A" && l.run_id === first.run_id));
      assert.equal(lines[lines.length - 1].exec_count, 1);
    } finally {
      await client.close();
    }
  });
});

test("message limit, unknown id, timeout retire, half frame, crash, unresponsive (D02, D03, D07)", { timeout: 60_000 }, async () => {
  // 未知响应 id → ProtocolError，且并发 close 幂等
  await withTemp("u", async (dir) => {
    const launcher = await fakeLauncher(dir);
    const client = await Client.connect({ workspace: dir, executable: launcher, env: { FAKE_MODE: "unknown_id" } });
    await assert.rejects(client.ping(), ProtocolError);
    await Promise.all(Array.from({ length: 10 }, () => client.close()));
    await assert.rejects(client.ping(), ProtocolError);
  });

  // 超时请求退休 id：迟到响应被忽略，连接保持健康
  await withTemp("late", async (dir) => {
    const launcher = await fakeLauncher(dir);
    const client = await Client.connect({ workspace: dir, executable: launcher, timeoutMs: 2000, env: { FAKE_MODE: "late_response" } });
    try {
      await assert.rejects(client.ping({ timeoutMs: 150 }), TimeoutError);
      assert.equal(await client.ping(), true);
      await sleep(550);
      assert.equal(await client.ping(), true);
    } finally {
      await client.close();
    }
  });

  // 8 MiB 内大帧通过，超 8 MiB 立即 ProtocolError；UTF-8 跨 chunk 正常；非法 JSON ProtocolError
  await withTemp("big", async (dir) => {
    const launcher = await fakeLauncher(dir);
    const client = await Client.connect({ workspace: dir, executable: launcher, timeoutMs: 5000, env: { FAKE_MODE: "oversized" } });
    try {
      assert.equal(await client.ping(), true);
      await assert.rejects(client.ping(), (e) => e instanceof ProtocolError && e.category === "protocol");
    } finally {
      await client.close();
    }

    const u = await Client.connect({ workspace: dir, executable: launcher, env: { FAKE_MODE: "utf8_split" } });
    assert.equal(await u.ping(), true);
    await u.close();

    const b = await Client.connect({ workspace: dir, executable: launcher, env: { FAKE_MODE: "invalid_json" } });
    await assert.rejects(b.ping(), ProtocolError);
    await b.close();
  });

  // 半帧 EOF → DisconnectedError
  await withTemp("hf", async (dir) => {
    const launcher = await fakeLauncher(dir);
    const client = await Client.connect({ workspace: dir, executable: launcher, env: { FAKE_MODE: "half_frame" } });
    await assert.rejects(client.ping(), (e) => e instanceof DisconnectedError && e.category === "disconnected");
    await client.close();
  });

  // SIGKILL 子进程 → 挂起请求立即 DisconnectedError，并发 close 幂等不抛错
  await withTemp("crash", async (dir) => {
    const launcher = await fakeLauncher(dir);
    const client = await Client.connect({ workspace: dir, executable: launcher, timeoutMs: 10_000, env: { FAKE_MODE: "crash" } });
    const t0 = Date.now();
    await assert.rejects(client.ping(), DisconnectedError);
    assert.ok(Date.now() - t0 < 3000);
    await Promise.all(Array.from({ length: 12 }, () => client.close()));
    await client.close();
  });

  // 子进程无响应 → TimeoutError 且并发 close 清理挂起请求
  await withTemp("hang", async (dir) => {
    const launcher = await fakeLauncher(dir);
    const client = await Client.connect({ workspace: dir, executable: launcher, timeoutMs: 2000, env: { FAKE_MODE: "unresponsive" } });
    for (let i = 0; i < 3; i++) {
      await assert.rejects(client.ping({ timeoutMs: 150 }), TimeoutError);
    }
    const inflight = Array.from({ length: 5 }, () =>
      client.ping({ timeoutMs: 5000 }).then(
        () => "unexpected-resolve",
        (e) => e,
      ));
    await sleep(20);
    await Promise.all(Array.from({ length: 8 }, () => client.close()));
    for (const p of inflight) {
      const err = await p;
      assert.notEqual(err, "unexpected-resolve");
      assert.ok(err instanceof Error);
    }
    await client.close();
  });
});

test("windows-style strings, chinese and space dirs and executable path (Q07)", { timeout: 30_000 }, async (t) => {
  if (!process.env.DJG_BIN) t.skip("DJG_BIN not set");
  await withTemp("q07", async (base) => {
    const ws = join(base, "工作 区 with space");
    await mkdir(join(ws, "子 目录"), { recursive: true });
    const binDir = join(base, "bin 目录");
    await mkdir(binDir);
    const exeName = process.platform === "win32" ? "djg.exe" : "djg";
    const copiedExe = join(binDir, exeName);
    await copyFile(resolve(process.env.DJG_BIN), copiedExe);
    if (process.platform !== "win32") await chmod(copiedExe, 0o755);
    const client = await Client.connect({
      workspace: ws, executable: copiedExe, env: { DAJIEGUO_HOME: join(base, "data home") },
    });
    try {
      assert.equal(await client.ping(), true);
      const s1 = await client.createSession(".");
      const s2 = await client.createSession("子 目录");
      assert.notEqual(s1.session_id, s2.session_id);
      await assert.rejects(client.createSession("C:\\Users\\张三\\space dir"), RpcError);
      assert.equal(await client.ping(), true);
    } finally {
      await client.close();
    }
  });
});

test("missing executable", async () => {
  await withTemp("missing", async (workspace) => {
    await assert.rejects(Client.connect({ workspace, executable: join(workspace, "missing") }), { code: "ENOENT" });
  });
});
