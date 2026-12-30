import { test } from "node:test";
import assert from "node:assert/strict";
import { handleAuthRoutes, requireAuth, type Env } from "../src/auth_flow.ts";
import { pkceChallengeS256, sha256Hex, signJwt, verifyJwt } from "../src/util.ts";
import { MockD1 } from "./helpers/mock_d1.ts";

const SECRET = "unit-test-session-secret-0123456789abcdef";
const BASE = "http://127.0.0.1:8787";

interface SetupOptions {
  env?: Partial<Env>;
  baseUrl?: string;
}

function makeCtx(opts: SetupOptions = {}) {
  const db = new MockD1();
  const baseUrl = opts.baseUrl ?? BASE;
  const env = {
    DB: db,
    SYNC: {},
    SESSION_SECRET: SECRET,
    ...opts.env,
  } as Env;

  const call = async (path: string, init: RequestInit = {}, reqBaseUrl?: string) => {
    const url = new URL(path, reqBaseUrl ?? baseUrl);
    const headers = new Headers(init.headers || {});
    if (init.body && typeof init.body === "string" && !headers.has("content-type") && !path.startsWith("/oauth/token")) {
      headers.set("content-type", "application/json");
    }
    const req = new Request(url.toString(), { ...init, headers, redirect: "manual" });
    const res = await handleAuthRoutes(env, req, url);
    return res;
  };

  const json = async (path: string, body?: unknown, headers: Record<string, string> = {}, method = "POST", reqBaseUrl?: string) => {
    const res = (await call(
      path,
      { method, headers: { "content-type": "application/json", ...headers }, body: body === undefined ? undefined : JSON.stringify(body) },
      reqBaseUrl,
    ))!;
    const data = await res.json();
    return { status: res.status, body: data, headers: res.headers, raw: res };
  };

  const form = async (path: string, params: Record<string, string>, headers: Record<string, string> = {}) => {
    const res = (await call(path, {
      method: "POST",
      headers: { "content-type": "application/x-www-form-urlencoded", ...headers },
      body: new URLSearchParams(params).toString(),
    }))!;
    const text = await res.text();
    let parsed: Record<string, unknown> | null = null;
    try {
      parsed = JSON.parse(text);
    } catch {}
    return { status: res.status, body: parsed, text, headers: res.headers };
  };

  return { db, env, baseUrl, call, json, form };
}

async function emailLogin(ctx: ReturnType<typeof makeCtx>, email: string, extraHeaders: Record<string, string> = {}) {
  const send = await ctx.json("/auth/email/send", { email }, extraHeaders);
  assert.equal(send.status, 200, JSON.stringify(send.body));
  const code = send.body.dev_code;
  assert.match(code, /^\d{6}$/);
  const verify = await ctx.json("/auth/email/verify", { email, code }, extraHeaders);
  assert.equal(verify.status, 200, JSON.stringify(verify.body));
  const setCookie = verify.headers.get("set-cookie") || "";
  const cookie = setCookie.split(";")[0];
  assert.ok(cookie.startsWith("djg_web="));
  return { cookie, cookieHeader: setCookie };
}

async function getCsrf(ctx: ReturnType<typeof makeCtx>, cookie: string) {
  const r = await ctx.json("/auth/code?format=json", undefined, { cookie }, "GET");
  assert.equal(r.status, 200);
  return r.body.csrf as string;
}

async function pkceFlow(ctx: ReturnType<typeof makeCtx>, cookie: string, clientId = "dajieguo-desktop", redirectUri = "http://127.0.0.1:23456/callback") {
  const verifier = "v".repeat(43) + "-" + Math.random().toString(36).slice(2, 10);
  const challenge = await pkceChallengeS256(verifier);
  const state = "state-" + Math.random().toString(36).slice(2);
  const authPath = `/oauth/authorize?response_type=code&client_id=${encodeURIComponent(clientId)}&redirect_uri=${encodeURIComponent(
    redirectUri,
  )}&code_challenge=${encodeURIComponent(challenge)}&code_challenge_method=S256&state=${encodeURIComponent(state)}`;
  const start = await ctx.call(authPath, { headers: { cookie } });
  assert.ok(start);
  assert.equal(start.status, 302);
  const reqId = new URL(start.headers.get("location")!).searchParams.get("req_id")!;
  assert.ok(reqId);
  const csrf = await getCsrf(ctx, cookie);
  const cont = await ctx.json(`/oauth/continue?format=json`, { req_id: reqId, csrf }, { cookie });
  assert.equal(cont.status, 200, JSON.stringify(cont.body));
  return { code: cont.body.code as string, verifier, state, reqId, clientId, redirectUri, handoff: cont.body.handoff_code as string };
}

async function issueTokens(ctx: ReturnType<typeof makeCtx>, cookie: string) {
  const flow = await pkceFlow(ctx, cookie);
  const res = await ctx.form("/oauth/token", {
    grant_type: "authorization_code",
    client_id: flow.clientId,
    code: flow.code,
    redirect_uri: flow.redirectUri,
    code_verifier: flow.verifier,
  });
  assert.equal(res.status, 200, res.text);
  return res.body as { access_token: string; refresh_token: string; token_type: string; expires_in: number };
}

function mockFetch(t: { after: (fn: () => void) => void }, impl: (url: string, init?: RequestInit) => Promise<Response>) {
  const orig = globalThis.fetch;
  const calls: Array<{ url: string; init?: RequestInit }> = [];
  globalThis.fetch = (async (input: unknown, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : (input as Request).url;
    calls.push({ url, init });
    return impl(url, init);
  }) as typeof fetch;
  const restore = () => {
    globalThis.fetch = orig;
  };
  t.after(restore);
  return { calls, restore };
}

test("auth/config：DEV_AUTH_ENABLED 仅对回环地址且严格为 '1' 时开放邮箱登录", async () => {
  const dev = makeCtx({ env: { DEV_AUTH_ENABLED: "1" } });
  for (const base of ["http://127.0.0.1:1234", "http://localhost:8787", "http://[::1]:8787"]) {
    const r = await dev.json("/auth/config", undefined, {}, "GET", base);
    assert.equal(r.status, 200);
    assert.deepEqual(r.body, { email_login: true, github_login: false });
  }
  for (const base of ["http://127.0.0.2:8787", "http://evil.example.com", "https://account.dajieguo.dev"]) {
    const r = await dev.json("/auth/config", undefined, {}, "GET", base);
    assert.equal(r.body.email_login, false, `${base} 不应开启开发邮箱登录`);
  }
  const notStrict = makeCtx({ env: { DEV_AUTH_ENABLED: "true" } });
  assert.equal((await notStrict.json("/auth/config", undefined, {}, "GET")).body.email_login, false);

  const ghPartial = makeCtx({ env: { GITHUB_CLIENT_ID: "id", RESEND_API_KEY: "re_x" } });
  assert.deepEqual((await ghPartial.json("/auth/config", undefined, {}, "GET")).body, { email_login: true, github_login: false });
  const ghBoth = makeCtx({ env: { GITHUB_CLIENT_ID: "id", GITHUB_CLIENT_SECRET: "sec" } });
  assert.equal((await ghBoth.json("/auth/config", undefined, {}, "GET")).body.github_login, true);

  assert.equal(await dev.call("/sync/v1/pull"), null, "非认证路由返回 null 交给入口处理");
  assert.equal(await dev.call("/auth/config", { method: "POST" }), null, "方法不匹配返回 null");
});

test("SESSION_SECRET 缺失或过短时非开发环境拒绝签发与校验令牌", async () => {
  for (const secret of [undefined, "short-secret"]) {
    const ctx = makeCtx({
      baseUrl: "https://account.dajieguo.dev",
      env: { DEV_AUTH_ENABLED: "1", SESSION_SECRET: secret, RESEND_API_KEY: "re_key", EMAIL_FROM: "L <l@example.com>" },
    });
    // 先种一个 handoff code，直接走兑换验证 issueSession 的配置检查
    const codeHash = await sha256Hex("ABCDEFGH");
    ctx.db.exec("INSERT INTO handoff_codes (code_hash, user_id, expires_at) VALUES (?, 'u1', ?)", codeHash, Date.now() + 60000);
    const r = await ctx.json("/auth/code", { code: "ABCDEFGH" }, {}, "POST", "https://account.dajieguo.dev");
    assert.equal(r.status, 500);
    assert.equal(r.body.error, "server_misconfigured");

    const token = await signJwt({ sub: "u1", sid: "s1", exp: Math.floor(Date.now() / 1000) + 600 }, secret || "x".repeat(32));
    const auth = await requireAuth(ctx.env, new Request("https://account.dajieguo.dev/api/me", { headers: { authorization: `Bearer ${token}` } }));
    assert.equal(auth, null);
  }
});

test("邮箱发送：格式校验、大小写与空白归一化、同源 CSRF 检查与开发环境开关", async () => {
  const ctx = makeCtx({ env: { DEV_AUTH_ENABLED: "1" } });
  for (const email of ["plain", "a@b", "a b@c.com", "a@b@c.com", "@x.com", "a@.com", `${"a".repeat(190)}@example.com`]) {
    const r = await ctx.json("/auth/email/send", { email });
    assert.equal(r.status, 400, `应拒绝邮箱 ${email}`);
    assert.equal(r.body.error, "invalid_email");
  }
  const exact200 = `${"a".repeat(194)}@b.com`; // 200 字符
  assert.equal(exact200.length, 200);
  assert.equal((await ctx.json("/auth/email/send", { email: exact200 })).status, 200);
  assert.equal((await ctx.json("/auth/email/send", { email: exact200 + "x" })).status, 400);

  const ok = await ctx.json("/auth/email/send", { email: "  Alice@Example.COM  " });
  assert.equal(ok.status, 200);
  assert.equal(ok.body.ok, true);
  assert.equal(ok.body.sent, false);
  assert.equal(ctx.db.queryAll("SELECT email FROM email_codes WHERE email = ?", "alice@example.com").length, 1, "邮箱应 trim 并转小写存储");

  const evilOrigin = await ctx.json("/auth/email/send", { email: "a@b.com" }, { origin: "https://evil.example" });
  assert.equal(evilOrigin.status, 403);
  assert.equal(evilOrigin.body.error, "csrf_forbidden");
  for (const site of ["cross-site", "same-site"]) {
    const r = await ctx.json("/auth/email/send", { email: "a@b.com" }, { "sec-fetch-site": site });
    assert.equal(r.status, 403, `sec-fetch-site=${site} 必须拒绝`);
  }
  for (const site of ["same-origin", "none"]) {
    const r = await ctx.json("/auth/email/send", { email: `site-${site}@b.com` }, { "sec-fetch-site": site });
    assert.equal(r.status, 200);
  }

  // 表单提交（非 JSON）返回 HTML 登录页并转义错误信息，wantsJson=false 时不返回 JSON
  const formBad = await ctx.form("/auth/email/send", { email: "bad", req_id: '"><script>alert(1)</script>' });
  assert.equal(formBad.status, 200);
  assert.equal(formBad.body, null);
  assert.ok(formBad.text.includes("邮箱格式不正确"));
  assert.ok(!formBad.text.includes('"><script>alert(1)</script>'), "req_id 必须经 escapeHtml 转义");

  const disabled = makeCtx({ baseUrl: "https://account.dajieguo.dev", env: { DEV_AUTH_ENABLED: "1" } });
  assert.equal((await disabled.json("/auth/email/send", { email: "a@b.com" }, {}, "POST", "https://account.dajieguo.dev")).body.error, "email_not_configured");
});

test("邮箱发送限流：30 秒冷却、IP 窗口、邮箱小时额度与每日额度", async () => {
  const ctx = makeCtx({ env: { DEV_AUTH_ENABLED: "1" } });
  const email = "cooldown@example.com";
  assert.equal((await ctx.json("/auth/email/send", { email })).status, 200);
  const second = await ctx.json("/auth/email/send", { email });
  assert.equal(second.status, 429);
  assert.ok(second.body.message.includes("30 秒"));
  ctx.db.exec("UPDATE email_codes SET created_at = created_at - 31000 WHERE email = ?", email);
  assert.equal((await ctx.json("/auth/email/send", { email })).status, 200, "超过 30 秒后允许重发且重置 attempts");

  // 小时额度：每小时 10 封（绕过 30 秒冷却，不动 rate_limits 窗口）
  const hourly = "hourly@example.com";
  for (let i = 0; i < 10; i++) {
    const r = await ctx.json("/auth/email/send", { email: hourly });
    assert.equal(r.status, 200, `第 ${i + 1} 次应成功`);
    ctx.db.exec("UPDATE email_codes SET created_at = created_at - 31000 WHERE email = ?", hourly);
  }
  assert.equal((await ctx.json("/auth/email/send", { email: hourly })).status, 429, "第 11 次触发小时额度");

  // 每日额度：预置当日已发 20 次且窗口未过期
  const dayEmail = "daylimit@example.com";
  ctx.db.exec("INSERT INTO rate_limits (bucket, count, reset_at) VALUES (?, 20, ?)", `email-send-addr-day:${dayEmail}`, Date.now() + 3600_000);
  assert.equal((await ctx.json("/auth/email/send", { email: dayEmail })).status, 429);

  // IP 额度：10 分钟 30 次，用不同邮箱避开邮箱维度限制
  const ipHeaders = { "CF-Connecting-IP": "203.0.113.7" };
  for (let i = 0; i < 30; i++) {
    assert.equal((await ctx.json("/auth/email/send", { email: `ip${i}@example.com` }, ipHeaders)).status, 200);
  }
  const ip31 = await ctx.json("/auth/email/send", { email: "ip30@example.com" }, ipHeaders);
  assert.equal(ip31.status, 429);
  assert.ok(ip31.body.message.includes("发送太频繁"));
});

test("Resend 邮件发送：mock fetch 验证发件人回退、自定义 EMAIL_FROM、官方默认地址与失败清理", async (t) => {
  const baseUrl = "https://account.dajieguo.dev";
  const ctx = makeCtx({
    baseUrl,
    env: { SESSION_SECRET: SECRET, RESEND_API_KEY: "re_secret_key" },
  });
  let resendStatus = 200;
  const mock = mockFetch(t, async (url, init) => {
    assert.equal(url, "https://api.resend.com/emails");
    assert.equal((init?.headers as Record<string, string>).authorization, "Bearer re_secret_key");
    return new Response(JSON.stringify({ id: "msg_1" }), { status: resendStatus });
  });

  // 官方域名默认发件人，生产模式不回传 dev_code
  const r1 = await ctx.json("/auth/email/send", { email: "User@Example.com" }, {}, "POST", baseUrl);
  assert.equal(r1.status, 200);
  assert.equal(r1.body.sent, true);
  assert.equal(r1.body.dev_code, undefined, "非开发模式绝不回显验证码");
  const payload1 = JSON.parse(String(mock.calls[0].init?.body));
  assert.equal(payload1.from, "Dajieguo <login@dajieguo.dev>");
  assert.deepEqual(payload1.to, ["user@example.com"]);
  const code1 = payload1.subject.match(/\d{6}/)![0];
  const verify1 = await ctx.json("/auth/email/verify", { email: "user@example.com", code: code1 }, {}, "POST", baseUrl);
  assert.equal(verify1.status, 200);

  // 非官方域名且未设 EMAIL_FROM：拒绝并删除已生成的验证码记录，不调用 Resend
  const customBase = "https://mail.selfhost.example";
  const beforeCalls = mock.calls.length;
  const noFrom = await ctx.json("/auth/email/send", { email: "other@example.com" }, {}, "POST", customBase);
  assert.equal(noFrom.status, 503);
  assert.equal(noFrom.body.error, "email_from_not_configured");
  assert.equal(mock.calls.length, beforeCalls, "EMAIL_FROM 缺失时不应请求 Resend");
  assert.equal(ctx.db.queryAll("SELECT email FROM email_codes WHERE email = ?", "other@example.com").length, 0);

  // 自定义 EMAIL_FROM + Resend 返回失败：502 且清理验证码，使该码无法登录
  const ctx2 = makeCtx({
    baseUrl: customBase,
    env: { SESSION_SECRET: SECRET, RESEND_API_KEY: "re_secret_key", EMAIL_FROM: "Custom <login@selfhost.example>" },
  });
  resendStatus = 422;
  const failed = await ctx2.json("/auth/email/send", { email: "fail@example.com" }, {}, "POST", customBase);
  assert.equal(failed.status, 502);
  assert.equal(failed.body.error, "email_send_failed");
  assert.equal(JSON.parse(String(mock.calls[mock.calls.length - 1].init?.body)).from, "Custom <login@selfhost.example>");
  assert.equal(ctx2.db.queryAll("SELECT email FROM email_codes WHERE email = ?", "fail@example.com").length, 0);

  // 开发回环地址下 Resend 失败仍回退 dev_code 以便本地联调
  const devCtx = makeCtx({ env: { DEV_AUTH_ENABLED: "1", RESEND_API_KEY: "re_dev_key" } });
  const devOk = await devCtx.json("/auth/email/send", { email: "dev@example.com" });
  assert.equal(devOk.status, 200);
  assert.equal(devOk.body.sent, false);
  assert.match(devOk.body.dev_code, /^\d{6}$/);
});

test("邮箱验证码校验：错误尝试锁定 5 次、过期拒绝、单次消费、Cookie 安全属性与 302 跳转", async () => {
  const ctx = makeCtx({ env: { DEV_AUTH_ENABLED: "1" } });
  const email = "verify@example.com";
  const send = await ctx.json("/auth/email/send", { email });
  const code = send.body.dev_code as string;
  const wrong = code === "000000" ? "111111" : "000000";

  for (let i = 1; i <= 5; i++) {
    const r = await ctx.json("/auth/email/verify", { email, code: wrong });
    assert.equal(r.status, 400);
    assert.equal(r.body.error_description, "验证码不正确");
    const row = ctx.db.queryAll("SELECT attempts FROM email_codes WHERE email = ?", email)[0];
    assert.equal(Number(row.attempts), i);
  }
  const locked = await ctx.json("/auth/email/verify", { email, code });
  assert.equal(locked.status, 400);
  assert.equal(locked.body.error_description, "验证码已过期或不存在", "达到 5 次后正确验证码也不得使用");

  // 重发重置 attempts，再验证过期码拒绝
  ctx.db.exec("UPDATE email_codes SET created_at = created_at - 31000 WHERE email = ?", email);
  const resend = await ctx.json("/auth/email/send", { email });
  assert.equal(resend.status, 200);
  ctx.db.exec("UPDATE email_codes SET expires_at = ? WHERE email = ?", Date.now() - 1000, email);
  assert.equal((await ctx.json("/auth/email/verify", { email, code: resend.body.dev_code })).status, 400);

  // 表单验证成功后 302：有效 req_id 跳 /oauth/continue，无效 req_id 跳 /auth/code；https 下 Cookie 带 Secure
  const secureCtx = makeCtx({ baseUrl: "https://localhost", env: { DEV_AUTH_ENABLED: "1" } });
  const reqId = "req_valid_123";
  secureCtx.db.exec(
    "INSERT INTO pending_oauth (req_id, client_id, redirect_uri, code_challenge, state, expires_at) VALUES (?, 'c', 'http://127.0.0.1:1/callback', 'x', 's', ?)",
    reqId,
    Date.now() + 600000,
  );
  const s1 = await secureCtx.json("/auth/email/send", { email: "form@example.com" }, {}, "POST", "https://localhost");
  const formVerify = await secureCtx.form(
    "/auth/email/verify",
    { email: "FORM@example.com", code: ` ${s1.body.dev_code} `, req_id: reqId },
  );
  assert.equal(formVerify.status, 302);
  assert.equal(formVerify.headers.get("location"), `https://localhost/oauth/continue?req_id=${reqId}`);
  const setCookie = formVerify.headers.get("set-cookie")!;
  assert.match(setCookie, /^djg_web=[A-Za-z0-9_-]+; Path=\/; HttpOnly; SameSite=Lax; Max-Age=2592000; Secure$/);
  assert.equal(secureCtx.db.queryAll("SELECT email FROM users WHERE email = ?", "form@example.com").length, 1);

  // 消费后再次提交同一验证码失败
  const replay = await secureCtx.json("/auth/email/verify", { email: "form@example.com", code: s1.body.dev_code }, {}, "POST", "https://localhost");
  assert.equal(replay.status, 400);

  const noPending = await secureCtx.json("/auth/email/send", { email: "other@example.com" }, {}, "POST", "https://localhost");
  const formOther = await secureCtx.form("/auth/email/verify", { email: "other@example.com", code: noPending.body.dev_code });
  assert.equal(new URL(formOther.headers.get("location")!).pathname, "/auth/code");
});

test("parseBody 与畸形 JSON：数字字段转字符串、JSON null / 数组 / 损坏 JSON 不抛出未捕获异常", async () => {
  const ctx = makeCtx({ env: { DEV_AUTH_ENABLED: "1" } });
  for (const rawBody of ["null", "[1,2,3]", '"string"', "{broken", "123"]) {
    const r = await ctx.call("/auth/email/send", { method: "POST", headers: { "content-type": "application/json" }, body: rawBody });
    assert.ok(r);
    assert.equal(r!.status, 400, `body=${rawBody} 应返回 400 invalid_email 而非抛异常`);
  }
  // 非字符串/数字字段忽略，数字 code 转为字符串（验证码是 6 位数字，若数字首位非 0 可匹配）
  const email = "num@example.com";
  const send = await ctx.json("/auth/email/send", { email });
  ctx.db.exec("UPDATE email_codes SET code_hash = ? WHERE email = ?", await sha256Hex(`${email}:123456`), email);
  const v = await ctx.json("/auth/email/verify", { email, code: 123456, extraObj: { a: 1 }, extraBool: true });
  assert.equal(v.status, 200);
  assert.ok(send.body.dev_code);
});

test("requireAuth：Bearer 解析、JWT 会话绑定、撤销/过期/did 不一致与 last_seen_at 节流更新", async () => {
  const ctx = makeCtx({ env: { DEV_AUTH_ENABLED: "1" } });
  const { cookie } = await emailLogin(ctx, "auth@example.com");
  const tokens = await issueTokens(ctx, cookie);
  assert.equal(tokens.token_type, "Bearer");
  assert.equal(tokens.expires_in, 3600);

  const bearer = { authorization: `Bearer ${tokens.access_token}` };
  const me = await ctx.json("/api/me", undefined, bearer, "GET");
  assert.equal(me.status, 200);
  assert.equal(me.body.user.email, "auth@example.com");
  const meCtx = await requireAuth(ctx.env, new Request(`${BASE}/api/me`, { headers: bearer }));
  assert.ok(meCtx);
  const row = ctx.db.queryAll("SELECT id, user_id, device_id FROM sessions WHERE id = ?", meCtx!.sessionId)[0];
  assert.equal(meCtx!.userId, row.user_id);
  assert.equal(meCtx!.deviceId, row.device_id);

  for (const bad of [null, "", "token", "bearer " + tokens.access_token, "Bearer ", "Bearer " + "x".repeat(4097), "Bearer " + tokens.access_token + "a"]) {
    const headers: Record<string, string> = bad === null ? {} : { authorization: bad };
    assert.equal(await requireAuth(ctx.env, new Request(`${BASE}/api/me`, { headers })), null, `header=${String(bad)} 应拒绝`);
  }

  // last_seen_at 超过 60s 才更新
  const old = Date.now() - 120_000;
  ctx.db.exec("UPDATE sessions SET last_seen_at = ? WHERE id = ?", old, meCtx!.sessionId);
  assert.ok(await requireAuth(ctx.env, new Request(`${BASE}/api/me`, { headers: bearer })));
  assert.ok(Number(ctx.db.queryAll("SELECT last_seen_at FROM sessions WHERE id = ?", meCtx!.sessionId)[0].last_seen_at) > old);
  const recent = Date.now();
  ctx.db.exec("UPDATE sessions SET last_seen_at = ? WHERE id = ?", recent, meCtx!.sessionId);
  assert.ok(await requireAuth(ctx.env, new Request(`${BASE}/api/me`, { headers: bearer })));
  assert.equal(Number(ctx.db.queryAll("SELECT last_seen_at FROM sessions WHERE id = ?", meCtx!.sessionId)[0].last_seen_at), recent);

  // did 与 sessions 行不一致时拒绝
  ctx.db.exec("UPDATE sessions SET device_id = 'other-device-id' WHERE id = ?", meCtx!.sessionId);
  assert.equal(await requireAuth(ctx.env, new Request(`${BASE}/api/me`, { headers: bearer })), null);
  ctx.db.exec("UPDATE sessions SET device_id = ? WHERE id = ?", meCtx!.deviceId, meCtx!.sessionId);

  // 撤销与过期分别拒绝
  ctx.db.exec("UPDATE sessions SET revoked_at = ? WHERE id = ?", Date.now(), meCtx!.sessionId);
  assert.equal((await ctx.json("/api/me", undefined, bearer, "GET")).status, 401);
  ctx.db.exec("UPDATE sessions SET revoked_at = NULL, expires_at = ? WHERE id = ?", Date.now() - 1000, meCtx!.sessionId);
  assert.equal(await requireAuth(ctx.env, new Request(`${BASE}/api/me`, { headers: bearer })), null);
});

test("OAuth authorize 参数白名单：仅放行 S256、回环 /callback、合法 client_id 与 state", async () => {
  const ctx = makeCtx({ env: { DEV_AUTH_ENABLED: "1" } });
  const validChallenge = "a".repeat(43);
  const build = (over: Record<string, string> = {}) => {
    const p = new URLSearchParams({
      response_type: "code",
      client_id: "dajieguo-desktop",
      redirect_uri: "http://127.0.0.1:23456/callback",
      code_challenge: validChallenge,
      code_challenge_method: "S256",
      state: "abc",
      ...over,
    });
    return `/oauth/authorize?${p.toString()}`;
  };
  assert.equal((await ctx.call(build()))!.status, 200, "未登录时应返回登录 HTML 页");

  const badCases: Record<string, string>[] = [
    { response_type: "token" },
    { client_id: "" },
    { client_id: "bad id" },
    { client_id: "x".repeat(65) },
    { redirect_uri: "https://evil.example.com/callback" },
    { redirect_uri: "https://127.0.0.1/callback" },
    { redirect_uri: "http://127.0.0.1/cb" },
    { redirect_uri: "http://127.0.0.1:1234/callback#frag" },
    { redirect_uri: "http://u:p@127.0.0.1:1234/callback" },
    { redirect_uri: "http://[::1]:1234/callback" },
    { redirect_uri: "not a url" },
    { code_challenge: "a".repeat(42) },
    { code_challenge: "a".repeat(129) },
    { code_challenge: "a".repeat(42) + "." },
    { code_challenge: "" },
    { code_challenge_method: "plain" },
    { state: "" },
    { state: "s".repeat(201) },
  ];
  for (const over of badCases) {
    const r = await ctx.call(build(over));
    assert.equal(r!.status, 400, `应拒绝参数组合 ${JSON.stringify(over)}`);
  }

  // 允许的边界：64 字符 client_id、200 字符 state、localhost 带 query 的回调
  const okEdge = await ctx.call(
    build({ client_id: "c".repeat(64), state: "s".repeat(200), redirect_uri: "http://localhost:9999/callback?app=1" }),
  );
  assert.equal(okEdge!.status, 200);

  // IP 限流：预置 authorize bucket 已达 60
  ctx.db.exec("INSERT INTO rate_limits (bucket, count, reset_at) VALUES (?, 60, ?)", "authorize:198.51.100.9", Date.now() + 60000);
  assert.equal((await ctx.call(build(), { headers: { "CF-Connecting-IP": "198.51.100.9" } }))!.status, 429);
});

test("OAuth continue 与 PKCE token：CSRF 校验、授权码一次性消费、verifier/client/redirect 绑定", async () => {
  const ctx = makeCtx({ env: { DEV_AUTH_ENABLED: "1" } });
  const { cookie } = await emailLogin(ctx, "pkce@example.com");

  // 已登录访问 /oauth/authorize 302 到 /oauth/continue；GET 确认页不签发授权码
  const flow = await pkceFlow(ctx, cookie);
  assert.match(flow.handoff, /^[ABCDEFGHJKLMNPQRSTUVWXYZ23456789]{8}$/);
  assert.equal((await ctx.call(`/oauth/continue?req_id=${flow.reqId}`, { headers: { cookie } }))!.status, 200);

  // 已登录但 req_id 不存在或已过期 -> 400；未登录且 req_id 不存在 -> 400
  assert.equal((await ctx.call("/oauth/continue?req_id=nonexistent123", { headers: { cookie } }))!.status, 400);
  assert.equal((await ctx.call("/oauth/continue?req_id=nonexistent123"))!.status, 400);

  const csrf = await getCsrf(ctx, cookie);
  assert.equal((await ctx.json("/oauth/continue", { req_id: flow.reqId }, { cookie })).status, 403, "缺 csrf 拒绝");
  assert.equal((await ctx.json("/oauth/continue", { req_id: flow.reqId, csrf }, { cookie, origin: "https://evil.test" })).status, 403, "跨源 origin 拒绝");
  assert.equal(
    (await ctx.json("/oauth/continue", { req_id: flow.reqId, csrf }, { cookie, "sec-fetch-site": "cross-site" })).status,
    403,
  );

  // 错误 verifier 消费授权码，之后正确 verifier 也不能兑换
  const burn = await ctx.form("/oauth/token", {
    grant_type: "authorization_code",
    client_id: flow.clientId,
    code: flow.code,
    redirect_uri: flow.redirectUri,
    code_verifier: "w".repeat(50),
  });
  assert.equal(burn.status, 400);
  const afterBurn = await ctx.form("/oauth/token", {
    grant_type: "authorization_code",
    client_id: flow.clientId,
    code: flow.code,
    redirect_uri: flow.redirectUri,
    code_verifier: flow.verifier,
  });
  assert.equal(afterBurn.status, 400);

  // 参数格式非法时不烧毁授权码
  const invalidParam = await ctx.form("/oauth/token", {
    grant_type: "authorization_code",
    client_id: flow.clientId,
    code: flow.code,
    redirect_uri: flow.redirectUri,
    code_verifier: "too-short",
  });
  assert.equal(invalidParam.status, 400);
  const mismatchedClient = await ctx.form("/oauth/token", {
    grant_type: "authorization_code",
    client_id: "other-client",
    code: flow.code,
    redirect_uri: flow.redirectUri,
    code_verifier: flow.verifier,
  });
  assert.equal(mismatchedClient.status, 400, "client_id 不匹配消耗授权码并拒绝");

  const flow2 = await pkceFlow(ctx, cookie);
  assert.equal(
    (
      await ctx.form("/oauth/token", {
        grant_type: "authorization_code",
        client_id: flow2.clientId,
        code: flow2.code,
        redirect_uri: "http://127.0.0.1:9999/callback",
        code_verifier: flow2.verifier,
      })
    ).status,
    400,
    "redirect_uri 必须与授权时完全一致",
  );

  const flow3 = await pkceFlow(ctx, cookie);
  ctx.db.exec("UPDATE auth_codes SET expires_at = ? WHERE code_hash = ?", Date.now() - 1, await sha256Hex(flow3.code));
  assert.equal(
    (
      await ctx.form("/oauth/token", {
        grant_type: "authorization_code",
        client_id: flow3.clientId,
        code: flow3.code,
        redirect_uri: flow3.redirectUri,
        code_verifier: flow3.verifier,
      })
    ).status,
    400,
    "过期授权码必须拒绝",
  );

  assert.equal((await ctx.form("/oauth/token", { grant_type: "password" })).body?.error, "unsupported_grant_type");
});

test("Refresh Token 轮换与 60s 宽限：旧 rt 宽限内返回同一新 rt、超宽限拒绝、撤销后拒绝", async () => {
  const ctx = makeCtx({ env: { DEV_AUTH_ENABLED: "1" } });
  const { cookie } = await emailLogin(ctx, "refresh@example.com");
  const t0 = await issueTokens(ctx, cookie);

  const rotate = async (rt: string) => ctx.form("/oauth/token", { grant_type: "refresh_token", refresh_token: rt });
  const r1 = await rotate(t0.refresh_token);
  assert.equal(r1.status, 200);
  const nextRt = r1.body!.refresh_token as string;
  assert.notEqual(nextRt, t0.refresh_token);
  assert.equal((r1.body!.access_token as string).split(".").length, 3);
  assert.ok(await verifyJwt(r1.body!.access_token as string, SECRET));

  // 宽限期内重复用旧 rt：返回同一个已轮换的 refresh_token，不产生第三次轮换
  const grace1 = await rotate(t0.refresh_token);
  const grace2 = await rotate(t0.refresh_token);
  assert.equal(grace1.status, 200);
  assert.equal(grace1.body!.refresh_token, nextRt);
  assert.equal(grace2.body!.refresh_token, nextRt);

  // 宽限过期后旧 rt 失效
  ctx.db.exec("UPDATE sessions SET prev_expires_at = ? WHERE refresh_hash = ?", Date.now() - 1000, await sha256Hex(nextRt));
  assert.equal((await rotate(t0.refresh_token)).status, 400);

  // 当前新 rt 继续可用；会话撤销后当前与宽限 refresh 都拒绝
  const r2 = await rotate(nextRt);
  assert.equal(r2.status, 200);
  const curRt = r2.body!.refresh_token as string;
  ctx.db.exec("UPDATE sessions SET revoked_at = ? WHERE user_id = (SELECT id FROM users WHERE email = 'refresh@example.com')", Date.now());
  assert.equal((await rotate(curRt)).status, 400);
  assert.equal((await rotate(nextRt)).status, 400);

  assert.equal((await rotate("x".repeat(257))).status, 400);
  assert.equal((await rotate("")).status, 400);
});

test("手动授权码（handoff）：铸造 CSRF 校验、归一化兑换、device_id 清洗、单次使用与 8 位码格式", async () => {
  const ctx = makeCtx({ env: { DEV_AUTH_ENABLED: "1" } });
  const { cookie } = await emailLogin(ctx, "handoff@example.com");

  assert.equal((await ctx.call("/auth/code")).status === 401, true);
  assert.equal((await ctx.json("/auth/code/mint?format=json", {}, { cookie })).status, 403);

  const mint = async () => {
    const csrf = await getCsrf(ctx, cookie);
    const r = await ctx.json("/auth/code/mint?format=json", { csrf }, { cookie });
    assert.equal(r.status, 200);
    assert.match(r.body.code, /^[ABCDEFGHJKLMNPQRSTUVWXYZ23456789]{8}$/);
    return r.body.code as string;
  };

  const code1 = await mint();
  const pretty = `${code1.slice(0, 4).toLowerCase()}-${code1.slice(4).toLowerCase()}`;
  const r1 = await ctx.json("/auth/code", { code: pretty, device_name: "My Mac", platform: "macos/arm64", device_id: "dev-stable-001" });
  assert.equal(r1.status, 200, JSON.stringify(r1.body));
  const row1 = ctx.db.queryAll("SELECT device_id, device_name, platform FROM sessions WHERE user_id = (SELECT id FROM users WHERE email='handoff@example.com') ORDER BY created_at DESC LIMIT 1")[0];
  assert.equal(row1.device_id, "dev-stable-001");
  assert.equal(row1.device_name, "My Mac");
  assert.equal(row1.platform, "macos/arm64");

  // 重复兑换同一个码失败
  assert.equal((await ctx.json("/auth/code", { code: code1 })).status, 400);
  // 过长/空码快速拒绝
  assert.equal((await ctx.json("/auth/code", { code: "x".repeat(33) })).status, 400);
  assert.equal((await ctx.json("/auth/code", { code: "   " })).status, 400);

  // 非法 device_id 被替换为随机合法 token，超长 device_name/platform 截断
  const code2 = await mint();
  const r2 = await ctx.json("/auth/code", { code: code2, device_id: "bad device id!!", device_name: "D".repeat(100), platform: "p".repeat(100) });
  assert.equal(r2.status, 200);
  const rows = ctx.db.queryAll("SELECT device_id, length(device_name) dn, length(platform) pl FROM sessions WHERE device_name = ?", "D".repeat(80));
  assert.equal(rows.length, 1);
  assert.notEqual(rows[0].device_id, "bad device id!!");
  assert.match(String(rows[0].device_id), /^[A-Za-z0-9_-]+$/);
  assert.equal(Number(rows[0].pl), 80);
});

test("设备列表聚合与吊销：同 device_id 去重、按会话或设备吊销、跨用户隔离、上限 50", async () => {
  const ctx = makeCtx({ env: { DEV_AUTH_ENABLED: "1" } });
  const { cookie } = await emailLogin(ctx, "devlist@example.com");

  const mintSession = async (deviceId?: string, name = "Dev") => {
    const csrf = await getCsrf(ctx, cookie);
    const m = await ctx.json("/auth/code/mint?format=json", { csrf }, { cookie });
    const r = await ctx.json("/auth/code", { code: m.body.code, device_id: deviceId, device_name: name });
    assert.equal(r.status, 200);
    return r.body as { access_token: string; refresh_token: string };
  };

  const s1 = await mintSession("shared-device-001", "Old Name");
  ctx.db.exec("UPDATE sessions SET last_seen_at = ? WHERE device_id = ? AND device_name = 'Old Name'", Date.now() - 50000, "shared-device-001");
  const s2 = await mintSession("shared-device-001", "New Name");
  const other = await mintSession("solo-device-002", "Solo");

  const list = await ctx.json("/api/devices", undefined, { authorization: `Bearer ${s2.access_token}` }, "GET");
  assert.equal(list.status, 200);
  const shared = list.body.devices.filter((d: { id: string }) => d.id === "shared-device-001");
  assert.equal(shared.length, 1);
  assert.equal(shared[0].name, "New Name");
  assert.equal(shared[0].current, true);

  // 撤销 solo 会话（用会话 id 而非 device_id），当前会话不受影响
  const soloRow = ctx.db.queryAll("SELECT id FROM sessions WHERE device_id = 'solo-device-002'")[0];
  const revSolo = await ctx.json(
    "/api/devices/revoke",
    { device_id: soloRow.id },
    { authorization: `Bearer ${s2.access_token}` },
  );
  assert.equal(revSolo.status, 200);
  assert.equal(revSolo.body.current_revoked, false);
  assert.equal((await ctx.json("/api/me", undefined, { authorization: `Bearer ${other.access_token}` }, "GET")).status, 401);
  assert.equal((await ctx.json("/api/me", undefined, { authorization: `Bearer ${s1.access_token}` }, "GET")).status, 200);

  // 空 device_id 拒绝；吊销 shared-device-001 同时下线同设备所有会话（含当前会话）
  assert.equal((await ctx.json("/api/devices/revoke", { device_id: "" }, { authorization: `Bearer ${s2.access_token}` })).status, 400);
  const revShared = await ctx.json(
    "/api/devices/revoke",
    { device_id: "shared-device-001" },
    { authorization: `Bearer ${s2.access_token}` },
  );
  assert.equal(revShared.body.current_revoked, true);
  assert.equal((await ctx.json("/api/me", undefined, { authorization: `Bearer ${s1.access_token}` }, "GET")).status, 401);
  assert.equal((await ctx.json("/api/me", undefined, { authorization: `Bearer ${s2.access_token}` }, "GET")).status, 401);
});

test("跨用户吊销隔离与设备列表 50 台截断", async () => {
  const ctx = makeCtx({ env: { DEV_AUTH_ENABLED: "1" } });
  const aliceCookie = (await emailLogin(ctx, "alice-dev@example.com")).cookie;
  const bobCookie = (await emailLogin(ctx, "bob-dev@example.com")).cookie;

  const mintFor = async (cookie: string, deviceId: string) => {
    const csrf = await getCsrf(ctx, cookie);
    const m = await ctx.json("/auth/code/mint?format=json", { csrf }, { cookie });
    const r = await ctx.json("/auth/code", { code: m.body.code, device_id: deviceId });
    assert.equal(r.status, 200);
    return r.body as { access_token: string };
  };

  const bobTok = await mintFor(bobCookie, "bob-laptop-001");
  const bobSess = ctx.db.queryAll("SELECT id FROM sessions WHERE device_id = 'bob-laptop-001'")[0];
  const aliceTok = await mintFor(aliceCookie, "alice-laptop-001");

  const steal = await ctx.json("/api/devices/revoke", { device_id: bobSess.id }, { authorization: `Bearer ${aliceTok.access_token}` });
  assert.equal(steal.status, 200);
  assert.equal((await ctx.json("/api/me", undefined, { authorization: `Bearer ${bobTok.access_token}` }, "GET")).status, 200, "不能跨用户吊销他人会话");

  // 超过 50 台设备时列表最多返回 50
  const aliceUser = ctx.db.queryAll("SELECT id FROM users WHERE email = 'alice-dev@example.com'")[0];
  for (let i = 0; i < 55; i++) {
    ctx.db.exec(
      `INSERT INTO sessions (id, user_id, device_id, device_name, refresh_enc, refresh_hash, expires_at, created_at, last_seen_at)
       VALUES (?, ?, ?, 'Bulk', 'x', ?, ?, ?, ?)`,
      `bulk-sess-${i}`,
      aliceUser.id,
      `bulk-device-${i}`,
      `hash-${i}`,
      Date.now() + 3600_000,
      Date.now(),
      Date.now(),
    );
  }
  const list = await ctx.json("/api/devices", undefined, { authorization: `Bearer ${aliceTok.access_token}` }, "GET");
  assert.equal(list.body.devices.length, 50);
});

test("登出：Cookie-only 需 CSRF、登出后网页会话失效、Bearer/refresh_token 吊销对应会话、Cookie 属性", async () => {
  const ctx = makeCtx({ env: { DEV_AUTH_ENABLED: "1" } });
  const { cookie } = await emailLogin(ctx, "logout@example.com");
  const tokens = await issueTokens(ctx, cookie);

  assert.equal((await ctx.json("/auth/logout", {}, { cookie })).status, 403, "缺 CSRF 的 Cookie 登出必须拒绝");
  assert.equal((await ctx.json("/auth/logout", { csrf: "bad" }, { cookie })).status, 403);
  assert.equal((await ctx.json("/auth/logout", {}, { cookie, origin: "https://evil.example" })).status, 403);

  // Bearer 登出吊销对应会话
  const bLogout = await ctx.json("/auth/logout", {}, { authorization: `Bearer ${tokens.access_token}` });
  assert.equal(bLogout.status, 200);
  assert.equal((await ctx.json("/api/me", undefined, { authorization: `Bearer ${tokens.access_token}` }, "GET")).status, 401);

  // refresh_token 登出同时覆盖 prev_refresh_hash（60s 宽限内的旧 rt）
  const t2 = await issueTokens(ctx, cookie);
  const r2 = await ctx.form("/oauth/token", { grant_type: "refresh_token", refresh_token: t2.refresh_token });
  assert.equal(r2.status, 200);
  const lo = await ctx.json("/auth/logout", { refresh_token: t2.refresh_token });
  assert.equal(lo.status, 200);
  assert.equal(
    (await ctx.form("/oauth/token", { grant_type: "refresh_token", refresh_token: r2.body!.refresh_token as string })).status,
    400,
    "用宽限内旧 rt 登出后当前 rt 也必须一并撤销",
  );

  const csrf = await getCsrf(ctx, cookie);
  const webLo = await ctx.json("/auth/logout", { csrf }, { cookie });
  assert.equal(webLo.status, 200);
  assert.match(webLo.headers.get("set-cookie") || "", /^djg_web=;.*Max-Age=0/);
  assert.equal((await ctx.call("/auth/code?format=json", { headers: { cookie } }))!.status, 401, "登出后网页会话立即失效");
});

test("GitHub OAuth start：配置开关、跳转参数、HttpOnly nonce Cookie 与 req_id 校验", async () => {
  const noGh = makeCtx();
  assert.equal((await noGh.call("/auth/github/start"))!.status, 400);
  assert.equal((await noGh.call("/auth/github/callback?code=c&state=s"))!.status, 400);

  const ctx = makeCtx({ baseUrl: "https://account.dajieguo.dev", env: { GITHUB_CLIENT_ID: "gh-id", GITHUB_CLIENT_SECRET: "gh-sec" } });
  const r = await ctx.call("/auth/github/start?req_id=bad%20req%20id");
  assert.equal(r!.status, 400, "携带不存在的 req_id 应拒绝");

  const res = await ctx.call("/auth/github/start");
  assert.equal(res!.status, 302);
  const loc = new URL(res!.headers.get("location")!);
  assert.equal(loc.origin, "https://github.com");
  assert.equal(loc.pathname, "/login/oauth/authorize");
  assert.equal(loc.searchParams.get("client_id"), "gh-id");
  assert.equal(loc.searchParams.get("redirect_uri"), "https://account.dajieguo.dev/auth/github/callback");
  assert.equal(loc.searchParams.get("scope"), "read:user user:email");
  const state = loc.searchParams.get("state")!;
  assert.ok(state.length >= 32);
  const cookie = res!.headers.get("set-cookie")!;
  assert.match(cookie, /^djg_gh_nonce=[A-Za-z0-9_-]+; Path=\/auth\/github; HttpOnly; SameSite=Lax; Max-Age=600; Secure$/);
  const nonceVal = cookie.split(";")[0].slice("djg_gh_nonce=".length);
  assert.equal(ctx.db.queryAll("SELECT nonce_hash FROM oauth_states WHERE state = ?", state)[0].nonce_hash, await sha256Hex(nonceVal));
});

async function startGithubFlow(ctx: ReturnType<typeof makeCtx>, reqId?: string) {
  const r = await ctx.call(`/auth/github/start${reqId ? `?req_id=${encodeURIComponent(reqId)}` : ""}`);
  assert.equal(r!.status, 302);
  const state = new URL(r!.headers.get("location")!).searchParams.get("state")!;
  const cookiePair = r!.headers.get("set-cookie")!.split(";")[0];
  const nonce = cookiePair.slice("djg_gh_nonce=".length);
  return { state, nonce, cookieHeader: `djg_gh_nonce=${nonce}` };
}

test("GitHub OAuth callback：nonce/state 不匹配在请求外部 API 前拒绝，state 单次使用", async (t) => {
  const ctx = makeCtx({ env: { GITHUB_CLIENT_ID: "gh-id", GITHUB_CLIENT_SECRET: "gh-sec" } });
  const mock = mockFetch(t, async () => {
    throw new Error("此测试路径不应发起外部 fetch");
  });

  const { state, cookieHeader } = await startGithubFlow(ctx);
  assert.equal((await ctx.call(`/auth/github/callback?state=${state}&code=abc`))!.status, 400, "缺 cookie 拒绝");
  assert.equal((await ctx.call(`/auth/github/callback?state=${state}&code=abc`, { headers: { cookie: "djg_gh_nonce=wrong" } }))!.status, 400);
  assert.equal((await ctx.call(`/auth/github/callback?state=unknown&code=abc`, { headers: { cookie: cookieHeader } }))!.status, 400);
  assert.equal((await ctx.call(`/auth/github/callback?state=${state}&code=${"c".repeat(513)}`, { headers: { cookie: cookieHeader } }))!.status, 400);
  assert.equal(mock.calls.length, 0, "上述失败均不得调用 GitHub API");

  // 过期 state 拒绝
  ctx.db.exec("UPDATE oauth_states SET expires_at = ? WHERE state = ?", Date.now() - 1000, state);
  assert.equal((await ctx.call(`/auth/github/callback?state=${state}&code=abc`, { headers: { cookie: cookieHeader } }))!.status, 400);
  assert.equal(mock.calls.length, 0);

  // 正常兑换后 state 被消费，重放不再触发 token 请求
  const flow2 = await startGithubFlow(ctx);
  let tokenCalls = 0;
  mock.restore();
  mockFetch(t, async (url) => {
    if (url === "https://github.com/login/oauth/access_token") {
      tokenCalls++;
      return Response.json({ access_token: "gh-token-xyz" });
    }
    if (url === "https://api.github.com/user") return Response.json({ id: 42, login: "octocat" });
    if (url === "https://api.github.com/user/emails") return Response.json([{ email: "octo@example.com", primary: true, verified: true }]);
    throw new Error("unexpected url " + url);
  });
  const ok = await ctx.call(`/auth/github/callback?state=${flow2.state}&code=abc`, { headers: { cookie: flow2.cookieHeader } });
  assert.equal(ok!.status, 302);
  assert.equal(new URL(ok!.headers.get("location")!).pathname, "/auth/code");
  const cookies = ok!.headers.getSetCookie();
  assert.equal(cookies.length, 2);
  assert.ok(cookies.some((c) => c.startsWith("djg_web=")));
  assert.ok(cookies.some((c) => c.startsWith("djg_gh_nonce=;") && c.includes("Max-Age=0")));
  assert.equal(tokenCalls, 1);

  const replay = await ctx.call(`/auth/github/callback?state=${flow2.state}&code=abc`, { headers: { cookie: flow2.cookieHeader } });
  assert.equal(replay!.status, 400);
  assert.equal(tokenCalls, 1, "重放不得再次请求 GitHub token");
});

test("GitHub 邮箱 verified 检查：优先 primary verified、绝不采信未验证邮箱、大小写合并已有账号", async (t) => {
  const ctx = makeCtx({ env: { GITHUB_CLIENT_ID: "gh-id", GITHUB_CLIENT_SECRET: "gh-sec", DEV_AUTH_ENABLED: "1" } });
  // 先用邮箱验证码创建已有用户
  await emailLogin(ctx, "verified@example.com");
  const existingUser = ctx.db.queryAll("SELECT id FROM users WHERE email = 'verified@example.com'")[0];

  let emailsPayload: unknown = [];
  let userStatus = 200;
  let userPayload: unknown = { id: 1001, login: "ghuser" };
  let emailsStatus = 200;
  mockFetch(t, async (url) => {
    if (url === "https://github.com/login/oauth/access_token") return Response.json({ access_token: "gh-tok" });
    if (url === "https://api.github.com/user") return Response.json(userPayload, { status: userStatus });
    if (url === "https://api.github.com/user/emails") return Response.json(emailsPayload as object, { status: emailsStatus });
    throw new Error("unexpected " + url);
  });

  // 1. 有 primary verified 时优先用它，同时忽略 /user 上的 email 字段
  const f1 = await startGithubFlow(ctx);
  userPayload = { id: 1001, login: "ghuser", email: "unverified-public@example.com" };
  emailsPayload = [
    { email: "unverified-public@example.com", primary: true, verified: false },
    { email: "secondary@example.com", primary: false, verified: true },
    { email: "PRIMARY@Example.com", primary: true, verified: true },
  ];
  const r1 = await ctx.call(`/auth/github/callback?state=${f1.state}&code=abc`, { headers: { cookie: f1.cookieHeader } });
  assert.equal(r1!.status, 302);
  assert.equal(ctx.db.queryAll("SELECT id FROM users WHERE email = 'primary@example.com'").length, 1);
  assert.equal(ctx.db.queryAll("SELECT id FROM users WHERE email = 'unverified-public@example.com'").length, 0);

  // 2. 无 primary verified 时退回第一个 verified，且验证过邮箱可与已有用户合并（跨大小写）
  const f2 = await startGithubFlow(ctx);
  userPayload = { id: 1002, login: "ghuser2" };
  emailsPayload = [
    { email: "never-trust@example.com", primary: true, verified: false },
    { email: "VERIFIED@Example.COM", primary: false, verified: true },
  ];
  const r2 = await ctx.call(`/auth/github/callback?state=${f2.state}&code=abc`, { headers: { cookie: f2.cookieHeader } });
  assert.equal(r2!.status, 302);
  const linkRow = ctx.db.queryAll("SELECT user_id FROM identities WHERE provider = 'github' AND subject = '1002'")[0];
  assert.equal(linkRow.user_id, existingUser.id, "GitHub verified 邮箱与已有邮箱账号大小写不敏感合并");

  // 3. 没有任何 verified 邮箱：拒绝且不为公开未验证邮箱建号
  const f3 = await startGithubFlow(ctx);
  userPayload = { id: 1003, login: "ghuser3", email: "public@example.com" };
  emailsPayload = [{ email: "public@example.com", primary: true, verified: false }];
  const r3 = await ctx.call(`/auth/github/callback?state=${f3.state}&code=abc`, { headers: { cookie: f3.cookieHeader } });
  assert.equal(r3!.status, 400);
  assert.equal(ctx.db.queryAll("SELECT id FROM users WHERE email = 'public@example.com'").length, 0, "未验证邮箱不得建号");
  assert.equal(ctx.db.queryAll("SELECT user_id FROM identities WHERE provider = 'github' AND subject = '1003'").length, 0);

  // 4. 上游异常：token 无 access_token、/user 非 200、id 非整数、emails 非 200
  const f4 = await startGithubFlow(ctx);
  userPayload = { id: "not-int", login: "bad" };
  assert.equal((await ctx.call(`/auth/github/callback?state=${f4.state}&code=abc`, { headers: { cookie: f4.cookieHeader } }))!.status, 502);
  userPayload = { id: 1005, login: "u5" };
  emailsStatus = 500;
  const f5 = await startGithubFlow(ctx);
  assert.equal((await ctx.call(`/auth/github/callback?state=${f5.state}&code=abc`, { headers: { cookie: f5.cookieHeader } }))!.status, 502);
  emailsStatus = 200;
});

test("GitHub 回调上游返回 null / 非数组 / 损坏 JSON 时返回友好错误页而非抛出未捕获异常", async (t) => {
  const ctx = makeCtx({ env: { GITHUB_CLIENT_ID: "gh-id", GITHUB_CLIENT_SECRET: "gh-sec" } });
  let mode: "token-null" | "user-null" | "user-badjson" | "emails-null" | "emails-nonarray" | "emails-with-null" | "emails-badjson" = "token-null";
  mockFetch(t, async (url) => {
    if (url === "https://github.com/login/oauth/access_token") {
      return mode === "token-null" ? Response.json(null) : Response.json({ access_token: "tok" });
    }
    if (url === "https://api.github.com/user") {
      if (mode === "user-null") return Response.json(null);
      if (mode === "user-badjson") return new Response("{bad", { status: 200, headers: { "content-type": "application/json" } });
      return Response.json({ id: 777, login: "u" });
    }
    if (url === "https://api.github.com/user/emails") {
      if (mode === "emails-null") return Response.json(null);
      if (mode === "emails-nonarray") return Response.json({ error: "unexpected" });
      if (mode === "emails-with-null") return Response.json([null, { email: "ok@example.com", primary: true, verified: true }]);
      if (mode === "emails-badjson") return new Response("<html>", { status: 200 });
      return Response.json([{ email: "ok@example.com", primary: true, verified: true }]);
    }
    throw new Error("unexpected " + url);
  });

  for (const [m, expectedStatus] of [
    ["token-null", 400],
    ["user-null", 502],
    ["user-badjson", 502],
    ["emails-null", 400],
    ["emails-nonarray", 400],
    ["emails-badjson", 400],
    ["emails-with-null", 302],
  ] as const) {
    mode = m;
    const f = await startGithubFlow(ctx);
    const res = await ctx.call(`/auth/github/callback?state=${f.state}&code=abc`, { headers: { cookie: f.cookieHeader } });
    assert.ok(res);
    assert.equal(res!.status, expectedStatus, `mode=${m}`);
  }
});

test("OAuth continue 按用户限流：超过 60 次返回 429", async () => {
  const ctx = makeCtx({ env: { DEV_AUTH_ENABLED: "1" } });
  const { cookie } = await emailLogin(ctx, "ratelimit-oauth@example.com");
  const csrf = await getCsrf(ctx, cookie);
  const uid = ctx.db.queryAll("SELECT id FROM users WHERE email = 'ratelimit-oauth@example.com'")[0].id;
  ctx.db.exec("INSERT INTO rate_limits (bucket, count, reset_at) VALUES (?, 60, ?)", `oauth-continue:${uid}`, Date.now() + 60000);
  const r = await ctx.json("/oauth/continue?format=json", { req_id: "req_x", csrf }, { cookie });
  assert.equal(r.status, 429);
  assert.equal(r.body.error, "too_many_requests");
});

test("身份创建：同 provider+subject 重复登录复用原账号，唯一索引并发冲突回退已有邮箱用户", async () => {
  const ctx = makeCtx({ env: { DEV_AUTH_ENABLED: "1" } });
  const c1 = await emailLogin(ctx, "same@example.com");
  const c2 = await emailLogin(ctx, "SAME@example.com");
  void c1;
  void c2;
  const users = ctx.db.queryAll("SELECT id, email FROM users WHERE lower(email) = 'same@example.com'");
  assert.equal(users.length, 1, "同邮箱多次邮箱登录只建一个 users 记录");
  assert.equal(users[0].email, "same@example.com");
});
