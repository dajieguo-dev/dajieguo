import { test } from "node:test";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { UserSync } from "../src/do.ts";
import worker from "../src/index.ts";
import { signJwt } from "../src/util.ts";
import { MockD1 } from "./helpers/mock_d1.ts";

function createDoState(raw: DatabaseSync) {
  return {
    storage: {
      sql: {
        exec(query: string, ...params: unknown[]) {
          const isSelect = query.trimStart().toUpperCase().startsWith("SELECT");
          if (isSelect) {
            const rows = raw.prepare(query).all(...(params as (string | number)[])).map((r) => ({ ...r }));
            return { toArray: () => rows };
          }
          if (params.length) raw.prepare(query).run(...(params as (string | number)[]));
          else raw.exec(query);
          return { toArray: () => [] };
        },
      },
      transactionSync<T>(fn: () => T): T {
        raw.exec("BEGIN");
        try {
          const out = fn();
          raw.exec("COMMIT");
          return out;
        } catch (err) {
          raw.exec("ROLLBACK");
          throw err;
        }
      },
    },
  } as unknown as DurableObjectState;
}

function makeDo() {
  const raw = new DatabaseSync(":memory:");
  const instance = new UserSync(createDoState(raw), {});
  const call = async (path: string, method = "GET", body?: unknown, rawBody?: string) => {
    const res = await instance.fetch(
      new Request(`https://do.internal${path}`, {
        method,
        headers: { "content-type": "application/json" },
        body: rawBody !== undefined ? rawBody : body !== undefined ? JSON.stringify(body) : undefined,
      }),
    );
    return { status: res.status, body: await res.json() };
  };
  return { raw, instance, call };
}

test("UserSync DO：push 写入与 device_id 截断、pull 分页/limit 夹紧/cursor 参数校验与冲突返回", async () => {
  const doh = makeDo();
  const items = Array.from({ length: 5 }, (_, i) => ({ key: `k.${i}`, base_rev: 0, value: { i } }));
  const pushed = await doh.call("/push", "POST", { items, device_id: "d".repeat(100) });
  assert.equal(pushed.status, 200);
  assert.equal(pushed.body.applied.length, 5);
  assert.equal(pushed.body.max_seq, 5);
  const devRow = doh.raw.prepare("SELECT DISTINCT device_id, length(device_id) len FROM sync_items").get() as { device_id: string; len: number };
  assert.equal(devRow.device_id, "d".repeat(80));
  assert.equal(Number(devRow.len), 80);

  const full = await doh.call("/pull", "POST", { cursor: 0, limit: 500 });
  assert.equal(full.status, 200);
  assert.equal(full.body.items.length, 5);
  assert.equal(full.body.has_more, false);
  assert.equal(full.body.epoch, 1);
  assert.equal(full.body.reset_seq, 0);
  assert.equal(full.body.head_seq, 5);
  assert.equal(full.body.items[0].key, "k.0");
  assert.deepEqual(full.body.items[0].value, { i: 0 });

  // 分页 limit=2 拉完 5 条且不重复不遗漏
  const seen: string[] = [];
  let cursor = 0;
  let pages = 0;
  for (;;) {
    const page = await doh.call("/pull", "POST", { cursor, limit: 2 });
    for (const it of page.body.items) seen.push(it.key);
    cursor = page.body.next_cursor;
    pages++;
    if (!page.body.has_more) break;
    assert.ok(pages <= 5);
  }
  assert.deepEqual(seen, ["k.0", "k.1", "k.2", "k.3", "k.4"]);
  assert.equal(pages, 3);
  assert.equal((await doh.call("/pull", "POST", { cursor: 5 })).body.items.length, 0);

  // limit 夹紧：0 / 负数 -> 1；超大 -> 500
  assert.equal((await doh.call("/pull", "POST", { cursor: 0, limit: 0 })).body.items.length, 1);
  assert.equal((await doh.call("/pull", "POST", { cursor: 0, limit: -10 })).body.items.length, 1);
  assert.equal((await doh.call("/pull", "POST", { cursor: 0, limit: 99999 })).body.items.length, 5);

  for (const bad of [{ cursor: -1 }, { cursor: 1.5 }, { cursor: "abc" }, { limit: 1.5 }, { limit: "abc" }]) {
    const r = await doh.call("/pull", "POST", bad);
    assert.equal(r.status, 400);
    assert.deepEqual(r.body, { error: "bad_cursor" });
  }

  // 非字符串 device_id 存空串
  const nonStrDev = await doh.call("/push", "POST", { items: [{ key: "k.nondev", base_rev: 0, value: 1 }], device_id: 123 });
  assert.equal(nonStrDev.status, 200);
  assert.equal(doh.raw.prepare("SELECT device_id FROM sync_items WHERE key = 'k.nondev'").get().device_id, "");

  // 冲突返回当前服务端值且不推进 seq
  const conflict = await doh.call("/push", "POST", { items: [{ key: "k.0", base_rev: 0, value: "x" }] });
  assert.equal(conflict.status, 200);
  assert.equal(conflict.body.applied.length, 0);
  assert.equal(conflict.body.conflicts[0].value.i, 0);
  assert.equal(conflict.body.max_seq, nonStrDev.body.max_seq);

  const badPush = await doh.call("/push", "POST", { items: [] });
  assert.equal(badPush.status, 400);
  assert.equal(badPush.body.error, "bad_items");
  assert.equal(typeof badPush.body.message, "string");

  // 路由与非法 JSON
  assert.equal((await doh.call("/pull", "GET")).status, 404);
  assert.equal((await doh.call("/nope", "GET")).status, 404);
  assert.equal((await doh.call("/push", "POST", undefined, "{broken")).status, 400);

  // JSON null 字面量 body 不得抛出未捕获异常
  const nullPull = await doh.call("/pull", "POST", undefined, "null");
  assert.equal(nullPull.status, 200);
  const nullPush = await doh.call("/push", "POST", undefined, "null");
  assert.equal(nullPush.status, 400);
  assert.equal(nullPush.body.error, "bad_items");
});

test("UserSync DO：reset 推进 epoch/reset_seq、events 长轮询立即返回/推送唤醒/中断/超时", async () => {
  const doh = makeDo();
  await doh.call("/push", "POST", { items: [{ key: "a", base_rev: 0, value: 1 }] });

  // 已有更新时立即返回
  const immediate = await doh.call("/events?since_seq=0&timeout_ms=20000");
  assert.equal(immediate.status, 200);
  assert.equal(immediate.body.seq, 1);

  // 挂起后由 push 唤醒
  let settled = false;
  const pending = doh.instance.fetch(new Request("https://do.internal/events?since_seq=1&timeout_ms=5000")).then(async (r) => {
    settled = true;
    return r.json() as Promise<{ seq: number; epoch: number }>;
  });
  await new Promise((r) => setTimeout(r, 40));
  assert.equal(settled, false, "无新事件时请求应保持挂起");
  await doh.call("/push", "POST", { items: [{ key: "b", base_rev: 0, value: 2 }] });
  const woke = await pending;
  assert.ok(woke.seq >= 2);
  assert.equal(settled, true);

  // AbortSignal 触发时立即结束挂起
  const ac = new AbortController();
  const tAbort = Date.now();
  const abortP = doh.instance.fetch(new Request("https://do.internal/events?since_seq=100&timeout_ms=20000", { signal: ac.signal }));
  setTimeout(() => ac.abort(), 25);
  const abortRes = await abortP;
  assert.ok(Date.now() - tAbort < 1000, "abort 应立即唤醒而非等满超时");
  assert.equal(abortRes.status, 200);
  await abortRes.json();

  // 超时兜底（最小夹紧到 500ms）
  const tTimeout = Date.now();
  const timeoutRes = await doh.instance.fetch(new Request("https://do.internal/events?since_seq=999&timeout_ms=10"));
  assert.equal(timeoutRes.status, 200);
  assert.ok(Date.now() - tTimeout >= 450, "最小超时夹紧到 500ms");
  await timeoutRes.json();

  // reset：清空条目、epoch 与 reset_seq 前进，并唤醒挂起的监听
  const sinceBeforeReset = (await doh.call("/pull", "POST", {})).body.head_seq as number;
  const pendingReset = doh.instance.fetch(new Request(`https://do.internal/events?since_seq=${sinceBeforeReset}&timeout_ms=5000`));
  const reset = await doh.call("/reset", "POST", {});
  assert.equal(reset.status, 200);
  assert.equal(reset.body.ok, true);
  assert.equal(reset.body.epoch, 2);
  assert.ok(reset.body.seq > sinceBeforeReset);
  const wokeByReset = (await (await pendingReset).json()) as { seq: number; epoch: number };
  assert.equal(wokeByReset.seq, reset.body.seq);
  assert.equal(wokeByReset.epoch, 2);

  const after = await doh.call("/pull", "POST", { cursor: 0 });
  assert.equal(after.body.items.length, 0);
  assert.equal(after.body.epoch, 2);
  assert.equal(after.body.reset_seq, reset.body.seq);
  assert.equal(after.body.head_seq, reset.body.seq);

  const rePush = await doh.call("/push", "POST", { items: [{ key: "after", base_rev: 0, value: "fresh" }] });
  assert.ok(rePush.body.applied[0].rev > reset.body.seq);
});

async function makeAccessToken(db: MockD1, secret: string, userId: string, deviceId: string, sessionId: string): Promise<string> {
  const now = Date.now();
  db.exec(
    `INSERT INTO sessions (id, user_id, device_id, device_name, refresh_enc, refresh_hash, expires_at, created_at, last_seen_at)
     VALUES (?, ?, ?, 'Test', 'enc', ?, ?, ?, ?)`,
    sessionId,
    userId,
    deviceId,
    `rh-${sessionId}`,
    now + 3600_000,
    now,
    now,
  );
  return signJwt({ sub: userId, sid: sessionId, did: deviceId, exp: Math.floor(now / 1000) + 3600 }, secret);
}

function makeWorkerEnv() {
  const db = new MockD1();
  const doMap = new Map<string, UserSync>();
  const rawMap = new Map<string, DatabaseSync>();
  let failReset = false;
  const SYNC = {
    idFromName: (name: string) => name,
    get: (id: string) => {
      if (!doMap.has(id)) {
        const raw = new DatabaseSync(":memory:");
        rawMap.set(id, raw);
        doMap.set(id, new UserSync(createDoState(raw), {}));
      }
      const inst = doMap.get(id)!;
      return {
        fetch: (req: Request) => {
          if (failReset && new URL(req.url).pathname === "/reset") {
            return Promise.resolve(Response.json({ error: "reset_failed" }, { status: 500 }));
          }
          return inst.fetch(req);
        },
      };
    },
  };
  const env = { DB: db, SYNC, SESSION_SECRET: SECRET };
  const secret = SECRET;
  const call = async (path: string, init: RequestInit = {}) => worker.fetch(new Request(`https://worker.test${path}`, init), env);
  return { db, env, secret, call, doMap, rawMap, setFailReset: (v: boolean) => { failReset = v; } };
}

const SECRET = "worker-test-secret-0123456789abcdefghijk";

test("Worker 入口：/health、404、/sync/v1 未登录拒绝、pull/push/events 参数与 5MiB/4MiB 双重限额", async () => {
  const w = makeWorkerEnv();
  const health = await w.call("/health");
  assert.equal(health.status, 200);
  assert.deepEqual(await health.json(), { ok: true, service: "dajieguo-account" });
  assert.equal(health.headers.get("cache-control"), "no-store");
  assert.equal((await w.call("/health", { method: "POST" })).status, 404);
  assert.equal((await w.call("/unknown")).status, 404);
  assert.equal((await w.call("/sync/v1/pull")).status, 401);
  assert.equal((await w.call("/sync/v1/keys")).status, 401);

  const tokenA = await makeAccessToken(w.db, w.secret, "user-a", "dev-a", "sess-a");
  const tokenB = await makeAccessToken(w.db, w.secret, "user-b", "dev-b", "sess-b");
  const authA = { authorization: `Bearer ${tokenA}` };

  for (const q of ["cursor=-1", "cursor=abc", "cursor=1.5", "limit=0", "limit=501", "limit=1.5", "limit=-1"]) {
    const r = await w.call(`/sync/v1/pull?${q}`, { headers: authA });
    assert.equal(r.status, 400, `query ${q} 应返回 400`);
    assert.deepEqual(await r.json(), { error: "bad_cursor" });
  }
  // 空字符串查询参数走默认值
  assert.equal((await w.call("/sync/v1/pull?cursor=&limit=", { headers: authA })).status, 200);
  // GET pull 也可用
  assert.equal((await w.call("/sync/v1/pull?limit=10", { headers: authA })).status, 200);

  // content-length 头超限直接 413（无需读 body）
  const hdrTooLarge = await w.call("/sync/v1/push", {
    method: "POST",
    headers: { ...authA, "content-length": String(6 * 1024 * 1024) },
    body: "{}",
  });
  assert.equal(hdrTooLarge.status, 413);
  assert.deepEqual(await hdrTooLarge.json(), { error: "too_large" });

  // content-length 头缺失/偏小时仍按实际字节数检查 5 MiB
  const bigBody = JSON.stringify({ items: [{ key: "big", base_rev: 0, value: "x".repeat(5 * 1024 * 1024 + 64) }] });
  const bodyTooLarge = await w.call("/sync/v1/push", { method: "POST", headers: { ...authA, "content-type": "application/json" }, body: bigBody });
  assert.equal(bodyTooLarge.status, 413);
  assert.deepEqual(await bodyTooLarge.json(), { error: "too_large" });

  // 小于 5 MiB 但超过 DO 4 MiB 批次上限的请求透传到 DO 并返回 400 bad_items
  const chunk = "b".repeat(200 * 1024);
  const midBody = JSON.stringify({ items: Array.from({ length: 21 }, (_, i) => ({ key: `b${i}`, base_rev: 0, value: chunk })) });
  const doLimit = await w.call("/sync/v1/push", { method: "POST", headers: { ...authA, "content-type": "application/json" }, body: midBody });
  assert.equal(doLimit.status, 400);
  assert.equal((await doLimit.json()).error, "bad_items");

  // 正常 push 后 pull 拉取，不同用户隔离
  const okPush = await w.call("/sync/v1/push", {
    method: "POST",
    headers: { ...authA, "content-type": "application/json" },
    body: JSON.stringify({ device_id: "dev-a", items: [{ key: "cfg.model", base_rev: 0, value: { m: "x" } }] }),
  });
  assert.equal(okPush.status, 200);
  assert.equal((await okPush.json()).applied.length, 1);
  const pullA = await (await w.call("/sync/v1/pull", { headers: authA })).json();
  assert.equal(pullA.items.length, 1);
  const pullB = await (await w.call("/sync/v1/pull", { headers: { authorization: `Bearer ${tokenB}` } })).json();
  assert.equal(pullB.items.length, 0, "不同 userId 路由到不同 DO");

  // events 在 Worker 层严格校验范围（不在 DO 夹紧），非法返回 400
  for (const q of ["since_seq=-1", "timeout_ms=100", "timeout_ms=30000", "timeout_ms=abc"]) {
    const r = await w.call(`/sync/v1/events?${q}`, { headers: authA });
    assert.equal(r.status, 400, `events ${q} 应 400`);
  }
  const evOk = await w.call("/sync/v1/events?since_seq=0&timeout_ms=500", { headers: authA });
  assert.equal(evOk.status, 200);
  assert.equal(((await evOk.json()) as { seq: number }).seq, 1);

  // /sync/v1/keys 的 PUT null body 在鉴权后不得抛出异常
  const nullKey = await w.call("/sync/v1/keys", {
    method: "PUT",
    headers: { ...authA, "content-type": "application/json" },
    body: "null",
  });
  assert.equal(nullKey.status, 400);
  assert.deepEqual(await nullKey.json(), { error: "bad_key_envelope", message: "密钥包格式不正确" });
});

test("Worker E2EE 密钥包与云端删除顺序：信封校验、不可覆盖、DELETE 先重置 DO 再删 D1 密钥包", async () => {
  const w = makeWorkerEnv();
  const token = await makeAccessToken(w.db, w.secret, "user-key", "dev-k", "sess-key");
  const auth = { authorization: `Bearer ${token}`, "content-type": "application/json" };

  const get0 = await (await w.call("/sync/v1/keys", { headers: auth })).json();
  assert.deepEqual(get0, { key: null });

  const salt = "S".repeat(20);
  const wrapped = "W".repeat(40);
  for (const bad of [
    { salt: "S".repeat(19), wrapped },
    { salt: "S".repeat(41), wrapped },
    { salt: "S".repeat(19) + "!", wrapped },
    { salt: "S".repeat(10) + " " + "S".repeat(9), wrapped },
    { salt, wrapped: "W".repeat(39) },
    { salt, wrapped: "W".repeat(201) },
    { salt, wrapped: "W".repeat(39) + "!" },
    { salt: 123, wrapped },
    {},
  ]) {
    const r = await w.call("/sync/v1/keys", { method: "PUT", headers: auth, body: JSON.stringify(bad) });
    assert.equal(r.status, 400, `应拒绝信封 ${JSON.stringify(bad)}`);
    assert.equal((await r.json()).error, "bad_key_envelope");
  }

  // 首尾空白会被 trim 后校验与存储
  const put1 = await w.call("/sync/v1/keys", { method: "PUT", headers: auth, body: JSON.stringify({ salt: `  ${salt} `, wrapped_dek: wrapped }) });
  assert.equal(put1.status, 200);
  assert.deepEqual(await put1.json(), { ok: true });

  for (const replace of [false, true, undefined]) {
    const dup = await w.call("/sync/v1/keys", {
      method: "PUT",
      headers: auth,
      body: JSON.stringify({ salt: "X".repeat(24), wrapped_dek: "Y".repeat(120), replace }),
    });
    assert.equal(dup.status, 409, `replace=${String(replace)} 不得覆盖密钥包`);
    assert.equal((await dup.json()).error, "key_exists");
  }
  assert.deepEqual(await (await w.call("/sync/v1/keys", { headers: auth })).json(), { key: { salt, wrapped_dek: wrapped } });

  // 写入一些同步数据后测试 DO 重置失败时保留 D1 密钥包
  await w.call("/sync/v1/push", { method: "POST", headers: auth, body: JSON.stringify({ items: [{ key: "k", base_rev: 0, value: 1 }] }) });
  w.setFailReset(true);
  const delFail = await w.call("/sync/v1", { method: "DELETE", headers: auth });
  assert.equal(delFail.status, 500);
  w.setFailReset(false);
  assert.notDeepEqual(await (await w.call("/sync/v1/keys", { headers: auth })).json(), { key: null }, "DO 重置失败时 D1 密钥包必须保留");
  assert.equal(((await (await w.call("/sync/v1/pull", { headers: auth })).json()) as { items: unknown[] }).items.length, 1, "DO 数据未丢");

  const delOk = await w.call("/sync/v1", { method: "DELETE", headers: auth });
  assert.equal(delOk.status, 200);
  assert.deepEqual(await (await w.call("/sync/v1/keys", { headers: auth })).json(), { key: null });
  const afterDelPull = (await (await w.call("/sync/v1/pull", { headers: auth })).json()) as { items: unknown[]; epoch: number };
  assert.equal(afterDelPull.items.length, 0);
  assert.equal(afterDelPull.epoch, 2);

  assert.equal((await w.call("/sync/v1/keys", { method: "DELETE", headers: auth })).status, 404);
});
