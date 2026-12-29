// 对运行中的本地 wrangler dev 做真实 HTTP 集成测试（D1 + Durable Object 本地 workerd 环境）。
// 运行：BASE_URL=http://127.0.0.1:18791 node account/test/e2e.mjs

import assert from "node:assert/strict";
import crypto from "node:crypto";

const BASE = process.env.BASE_URL || "http://127.0.0.1:18791";

if (!/^http:\/\/127\.0\.0\.1:\d+$/.test(BASE)) {
  throw new Error("集成测试仅允许本机回环地址 http://127.0.0.1:端口");
}

function b64url(buf) {
  return Buffer.from(buf).toString("base64").replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/g, "");
}

function pkce() {
  const verifier = b64url(crypto.randomBytes(32));
  const challenge = b64url(crypto.createHash("sha256").update(verifier).digest());
  return { verifier, challenge };
}

async function jsonFetch(path, opts = {}) {
  const headers = { ...(opts.headers || {}) };
  if (opts.json !== undefined) {
    headers["content-type"] = "application/json";
    opts = { ...opts, body: JSON.stringify(opts.json) };
  }
  const res = await fetch(`${BASE}${path}`, { ...opts, headers, redirect: opts.redirect || "follow" });
  const text = await res.text();
  let body = null;
  try {
    body = JSON.parse(text);
  } catch {}
  return { status: res.status, body, text, headers: res.headers, url: res.url };
}

function formPost(path, params, headers = {}) {
  return fetch(`${BASE}${path}`, {
    method: "POST",
    headers: { "content-type": "application/x-www-form-urlencoded", ...headers },
    body: new URLSearchParams(params),
  });
}

async function emailLogin(email) {
  const send = await jsonFetch("/auth/email/send", { method: "POST", json: { email } });
  assert.equal(send.status, 200, `email send failed: ${send.text}`);
  assert.ok(send.body.dev_code, "本地开发模式应返回 dev_code 供自动化测试");
  const verify = await jsonFetch("/auth/email/verify", {
    method: "POST",
    json: { email, code: send.body.dev_code },
  });
  assert.equal(verify.status, 200, `email verify failed: ${verify.text}`);
  const cookie = verify.headers.getSetCookie().find((c) => c.startsWith("djg_web=")).split(";")[0];
  return cookie;
}

async function getCsrf(cookie) {
  const res = await jsonFetch("/auth/code?format=json", { headers: { cookie } });
  assert.equal(res.status, 200);
  assert.ok(res.body.csrf, "expected csrf token from GET /auth/code?format=json");
  return res.body.csrf;
}

async function mintHandoff(cookie) {
  const csrf = await getCsrf(cookie);
  const res = await jsonFetch("/auth/code/mint?format=json", { method: "POST", headers: { cookie }, json: { csrf } });
  assert.equal(res.status, 200);
  assert.ok(res.body.code, "expected handoff code from POST /auth/code/mint");
  return res;
}

async function mintAuthCode(cookie, redirectUri = "http://127.0.0.1:23456/callback") {
  const { verifier, challenge } = pkce();
  const state = b64url(crypto.randomBytes(12));
  const authorizeUrl = `${BASE}/oauth/authorize?response_type=code&client_id=dajieguo-desktop&redirect_uri=${encodeURIComponent(
    redirectUri,
  )}&code_challenge=${encodeURIComponent(challenge)}&code_challenge_method=S256&state=${encodeURIComponent(state)}`;
  const first = await fetch(authorizeUrl, { headers: { cookie }, redirect: "manual" });
  assert.equal(first.status, 302);
  const loc = first.headers.get("location");
  const reqId = new URL(loc).searchParams.get("req_id");
  assert.ok(reqId, `expected req_id in redirect location, got ${loc}`);
  const csrf = await getCsrf(cookie);
  const badCont = await jsonFetch(`/oauth/continue?format=json`, { method: "POST", headers: { cookie }, json: { req_id: reqId } });
  assert.equal(badCont.status, 403);
  const cont = await jsonFetch(`/oauth/continue?format=json`, {
    method: "POST",
    headers: { cookie },
    json: { req_id: reqId, csrf },
  });
  assert.equal(cont.status, 200);
  assert.ok(cont.body.code && cont.body.handoff_code);
  assert.equal(cont.body.state, state);
  return { reqId, code: cont.body.code, verifier, redirectUri, state };
}

async function pkceExchange(cookie, redirectUri = "http://127.0.0.1:23456/callback") {
  const minted = await mintAuthCode(cookie, redirectUri);

  // 错误的 verifier 兑换失败并消耗授权码
  const bad = await formPost("/oauth/token", {
    grant_type: "authorization_code",
    client_id: "dajieguo-desktop",
    code: minted.code,
    redirect_uri: redirectUri,
    code_verifier: b64url(crypto.randomBytes(32)),
  });
  assert.equal(bad.status, 400);

  const second = await mintAuthCode(cookie, redirectUri);
  const exchange = async (c, clientId = "dajieguo-desktop") =>
    formPost("/oauth/token", {
      grant_type: "authorization_code",
      client_id: clientId,
      code: c,
      redirect_uri: redirectUri,
      code_verifier: second.verifier,
    });
  const okRes = await exchange(second.code);
  const okText = await okRes.text();
  assert.equal(okRes.status, 200, `token exchange failed: ${okText}`);
  const tokens = JSON.parse(okText);
  const replay = await exchange(second.code);
  assert.equal(replay.status, 400, "授权码必须一次性使用");

  // client_id 缺失或错误都必须拒绝
  const third = await mintAuthCode(cookie, redirectUri);
  const missingClient = await exchange(third.code, "");
  assert.equal(missingClient.status, 400, "缺失 client_id 不能绕过绑定校验");
  const goodAfterRejectedBeforeClaim = await formPost("/oauth/token", {
    grant_type: "authorization_code",
    client_id: "dajieguo-desktop",
    code: third.code,
    redirect_uri: redirectUri,
    code_verifier: third.verifier,
  });
  assert.equal(goodAfterRejectedBeforeClaim.status, 200, "参数格式在消费前被拒时不应烧毁授权码");
  return tokens;
}

async function main() {
  // 0. 非本地回环 redirect_uri 与安全响应头
  const openRedirect = await fetch(`${BASE}/oauth/authorize?response_type=code&client_id=dajieguo-desktop&redirect_uri=${encodeURIComponent("https://evil.example.com/callback")}&code_challenge=${"a".repeat(43)}&code_challenge_method=S256&state=x`);
  assert.equal(openRedirect.status, 400);
  const fragRedirect = await fetch(`${BASE}/oauth/authorize?response_type=code&client_id=dajieguo-desktop&redirect_uri=${encodeURIComponent("http://127.0.0.1:1234/callback#frag")}&code_challenge=${"a".repeat(43)}&code_challenge_method=S256&state=x`);
  assert.equal(fragRedirect.status, 400, "带 fragment 的 redirect_uri 必须拒绝");
  const noCookiePage = await fetch(`${BASE}/auth/code`);
  assert.match(noCookiePage.headers.get("content-security-policy") || "", /frame-ancestors 'none'/);
  assert.equal(noCookiePage.headers.get("x-frame-options"), "DENY");
  const cfg = await jsonFetch("/auth/config");
  assert.equal(cfg.body.email_login, true);
  assert.equal(cfg.body.github_login, true);

  // 邮箱验证码并发提交只有一次成功
  const concEmail = `conc-${Date.now()}@example.com`;
  const concSend = await jsonFetch("/auth/email/send", { method: "POST", json: { email: concEmail } });
  const concResults = await Promise.all([
    jsonFetch("/auth/email/verify", { method: "POST", json: { email: concEmail, code: concSend.body.dev_code } }),
    jsonFetch("/auth/email/verify", { method: "POST", json: { email: concEmail, code: concSend.body.dev_code } }),
  ]);
  assert.deepEqual(concResults.map((r) => r.status).sort(), [200, 400], "同一邮箱验证码并发使用只能成功一次");

  const aliceEmail = `alice-${Date.now()}-${Math.random().toString(36).slice(2, 8)}@example.com`;
  const cookie = await emailLogin(aliceEmail);
  const t0 = await pkceExchange(cookie);
  const authH = (t) => ({ authorization: `Bearer ${t.access_token}` });

  // 1. /api/me 与设备列表
  const me = await jsonFetch("/api/me", { headers: authH(t0) });
  assert.equal(me.status, 200);
  assert.equal(me.body.user.email, aliceEmail);

  // 2. 手动 8 位授权码并发兑换只有一个成功
  const hc = await mintHandoff(cookie);
  const redeemPair = await Promise.all([
    jsonFetch("/auth/code", { method: "POST", json: { code: hc.body.code, device_name: "Desktop A", platform: "macos/arm64" } }),
    jsonFetch("/auth/code", { method: "POST", json: { code: hc.body.code } }),
  ]);
  assert.deepEqual(redeemPair.map((r) => r.status).sort(), [200, 400], "同一手动码并发兑换只能成功一次");
  const tA = redeemPair.find((r) => r.status === 200).body;

  // 3. 刷新轮换 CAS：6 个并发请求拿同一旧 rt 全部 200 且收敛到同一个新 rt
  const concurrentRot = await Promise.all(
    Array.from({ length: 6 }, () =>
      formPost("/oauth/token", { grant_type: "refresh_token", client_id: "dajieguo-desktop", refresh_token: tA.refresh_token }).then(async (r) => ({
        status: r.status,
        body: await r.json(),
      })),
    ),
  );
  for (const r of concurrentRot) assert.equal(r.status, 200, `并发刷新失败: ${JSON.stringify(r.body)}`);
  const rotatedRts = new Set(concurrentRot.map((r) => r.body.refresh_token));
  assert.equal(rotatedRts.size, 1, "并发刷新必须收敛到同一个 refresh_token");
  const rotRt = [...rotatedRts][0];
  const followUp = await formPost("/oauth/token", {
    grant_type: "refresh_token",
    client_id: "dajieguo-desktop",
    refresh_token: rotRt,
  });
  assert.equal(followUp.status, 200, "收敛后的新 refresh token 必须能继续正常使用");
  const rot1 = await followUp.json();

  // GitHub state 未携带发起浏览器 Cookie 时必须在调外部 API 前拒绝
  const ghStart = await fetch(`${BASE}/auth/github/start`, { redirect: "manual" });
  assert.equal(ghStart.status, 302);
  const ghLoc = new URL(ghStart.headers.get("location"));
  const ghState = ghLoc.searchParams.get("state");
  const ghCbBadCookie = await fetch(`${BASE}/auth/github/callback?code=fake&state=${encodeURIComponent(ghState)}`, {
    headers: { cookie: "djg_gh_nonce=wrong-cookie" },
  });
  assert.equal(ghCbBadCookie.status, 400, "GitHub callback 必须校验发起浏览器的 HttpOnly nonce");

  // 4. 第二台设备用手动码登录，两台设备同步与冲突仲裁
  const hc2 = await mintHandoff(cookie);
  const dev2 = await jsonFetch("/auth/code", { method: "POST", json: { code: hc2.body.code, device_name: "Desktop B", platform: "windows/x64" } });
  const tB = dev2.body;

  const pushA = await jsonFetch("/sync/v1/push", {
    method: "POST",
    headers: authH(rot1),
    json: {
      device_id: "dev-a",
      items: [
        { key: "defaults.model", base_rev: 0, value: { model: "m-a" } },
        { key: "agent.instructions", base_rev: 0, value: "hello A" },
        { key: "secret:cred:p@header:x-key", base_rev: 0, value: { enc: "x" } },
      ],
    },
  });
  assert.equal(pushA.status, 200, pushA.text);
  assert.equal(pushA.body.applied.length, 3);

  const pullB = await jsonFetch("/sync/v1/pull?cursor=0&limit=500", { headers: authH(tB) });
  assert.equal(pullB.status, 200);
  assert.equal(pullB.body.items.length, 3);
  assert.equal(pullB.body.has_more, false);
  assert.equal(pullB.body.epoch, 1);
  const modelRev = pullB.body.items.find((i) => i.key === "defaults.model").rev;

  const badCursor = await jsonFetch("/sync/v1/pull?cursor=-1", { headers: authH(tB) });
  assert.equal(badCursor.status, 400);
  const badLimit = await jsonFetch("/sync/v1/pull?limit=abc", { headers: authH(tB) });
  assert.equal(badLimit.status, 400);
  const dupPush = await jsonFetch("/sync/v1/push", {
    method: "POST",
    headers: authH(tB),
    json: { device_id: "dev-b", items: [{ key: "a", base_rev: 0, value: 1 }, { key: "a", base_rev: 0, value: 2 }] },
  });
  assert.equal(dupPush.status, 400, "同批重复 key 必须明确拒绝");

  // 分页：limit=1 时 has_more=true 且 next_cursor 不跳过条目
  const page1 = await jsonFetch("/sync/v1/pull?cursor=0&limit=1", { headers: authH(tB) });
  assert.equal(page1.body.items.length, 1);
  assert.equal(page1.body.has_more, true);
  const page2 = await jsonFetch(`/sync/v1/pull?cursor=${page1.body.next_cursor}&limit=1`, { headers: authH(tB) });
  assert.equal(page2.body.items.length, 1);
  assert.notEqual(page1.body.items[0].key, page2.body.items[0].key);

  const conflictPush = await jsonFetch("/sync/v1/push", {
    method: "POST",
    headers: authH(tB),
    json: { device_id: "dev-b", items: [{ key: "defaults.model", base_rev: 0, value: { model: "m-bad" } }] },
  });
  assert.equal(conflictPush.status, 200);
  assert.equal(conflictPush.body.applied.length, 0);
  assert.equal(conflictPush.body.conflicts.length, 1);
  assert.equal(conflictPush.body.conflicts[0].value.model, "m-a");

  // 长轮询：挂起期间 B 写入新条目，事件请求应立即被唤醒
  const since = pullB.body.next_cursor;
  const tStart = Date.now();
  const pendingEvent = fetch(`${BASE}/sync/v1/events?since_seq=${since}&timeout_ms=15000`, { headers: authH(tB) });
  await new Promise((r) => setTimeout(r, 200));
  const pushB = await jsonFetch("/sync/v1/push", {
    method: "POST",
    headers: authH(tB),
    json: { device_id: "dev-b", items: [{ key: "defaults.model", base_rev: modelRev, value: { model: "m-b" } }] },
  });
  assert.equal(pushB.body.applied.length, 1);
  const evRes = await pendingEvent;
  assert.equal(evRes.status, 200);
  const evBody = await evRes.json();
  assert.ok(evBody.seq > since);
  assert.ok(Date.now() - tStart < 5000, "长轮询应在推送后立即唤醒");

  // 5. E2EE 密钥包：非 replace 重复写返回 409，replace:true 也不能绕过口令覆盖
  const putKey = await jsonFetch("/sync/v1/keys", {
    method: "PUT",
    headers: authH(rot1),
    json: { salt: "A".repeat(24), wrapped_dek: "B".repeat(120), replace: false },
  });
  assert.equal(putKey.status, 200);
  for (const replace of [false, true]) {
    const dupKey = await jsonFetch("/sync/v1/keys", {
      method: "PUT",
      headers: authH(rot1),
      json: { salt: "A".repeat(24), wrapped_dek: "C".repeat(120), replace },
    });
    assert.equal(dupKey.status, 409, "已有密钥包不能被直接覆盖");
  }
  const getKey = await jsonFetch("/sync/v1/keys", { headers: authH(tB) });
  assert.equal(getKey.body.key.wrapped_dek, "B".repeat(120));

  // 6. 未授权请求与跨用户隔离
  const unauth = await jsonFetch("/sync/v1/pull?cursor=0", {});
  assert.equal(unauth.status, 401);
  const cookieEve = await emailLogin(`eve-${Date.now()}-${Math.random().toString(36).slice(2, 8)}@example.com`);
  const tEve = await pkceExchange(cookieEve);
  const pullEve = await jsonFetch("/sync/v1/pull?cursor=0&limit=500", { headers: authH(tEve) });
  assert.equal(pullEve.body.items.length, 0, "不同账号同步数据必须完全隔离");
  const meEve = await jsonFetch("/api/me", { headers: authH(tEve) });
  assert.notEqual(meEve.body.user.id, me.body.user.id);

  // 7. 设备稳定 ID 去重与整台设备吊销、网页 Cookie 登出立即失效
  const mk = async () => {
    const h = await mintHandoff(cookie);
    const r = await jsonFetch("/auth/code", { method: "POST", json: { code: h.body.code, device_id: "shared-device-001" } });
    assert.equal(r.status, 200);
    return r.body;
  };
  const s1 = await mk();
  const s2 = await mk();
  const devList = await jsonFetch("/api/devices", { headers: authH(s1) });
  assert.equal(devList.body.devices.filter((d) => d.id === "shared-device-001").length, 1, "同一物理设备多次登录在列表里应聚合为一台");
  const rev = await jsonFetch("/api/devices/revoke", {
    method: "POST",
    headers: authH(s1),
    json: { device_id: "shared-device-001" },
  });
  assert.equal(rev.body.current_revoked, true);
  assert.equal((await jsonFetch("/api/me", { headers: authH(s1) })).status, 401);
  assert.equal((await jsonFetch("/api/me", { headers: authH(s2) })).status, 401, "同设备 ID 的另一会话也应一并下线");

  const logoutCsrf = await getCsrf(cookie);
  const badLogout = await jsonFetch("/auth/logout", { method: "POST", headers: { cookie }, json: {} });
  assert.equal(badLogout.status, 403, "仅靠 Cookie 登出缺少 CSRF Token 应被拒绝");
  await jsonFetch("/auth/logout", { method: "POST", headers: { cookie }, json: { csrf: logoutCsrf } });
  assert.equal((await jsonFetch("/auth/code?format=json", { headers: { cookie } })).status, 401, "网页登出后原 Cookie 立即失效");

  await jsonFetch("/auth/logout", { method: "POST", json: { refresh_token: tEve.refresh_token } });
  assert.equal((await jsonFetch("/api/me", { headers: authH(tEve) })).status, 401, "登出后旧 access token 立即失效");

  // 删除云端同步数据：代际递增、reset_seq 边界正确，新写入可从 reset_seq 正常拉到
  const delCloud = await jsonFetch("/sync/v1", { method: "DELETE", headers: authH(rot1) });
  assert.equal(delCloud.status, 200);
  assert.ok(delCloud.body.epoch > 1 && delCloud.body.seq > 0);
  assert.equal((await jsonFetch("/sync/v1/keys", { headers: authH(rot1) })).body.key, null);
  const pullAfterDel = await jsonFetch(`/sync/v1/pull?cursor=${pullB.body.next_cursor}&limit=500`, { headers: authH(rot1) });
  assert.equal(pullAfterDel.body.items.length, 0);
  assert.equal(pullAfterDel.body.epoch, delCloud.body.epoch);
  assert.equal(pullAfterDel.body.reset_seq, delCloud.body.seq);
  const rePush = await jsonFetch("/sync/v1/push", {
    method: "POST",
    headers: authH(rot1),
    json: { device_id: "dev-a", items: [{ key: "defaults.model", base_rev: 0, value: { model: "after-reset" } }] },
  });
  assert.equal(rePush.status, 200);
  assert.ok(rePush.body.applied[0].rev > delCloud.body.seq);
  const fromReset = await jsonFetch(`/sync/v1/pull?cursor=${delCloud.body.seq}&limit=500`, { headers: authH(rot1) });
  assert.equal(fromReset.body.items.length, 1);
  assert.equal(fromReset.body.items[0].value.model, "after-reset");

  console.log("ALL SERVER E2E CHECKS PASSED");
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
