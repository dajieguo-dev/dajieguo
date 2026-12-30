// 账号、登录网页、OAuth/PKCE 令牌接口与设备管理。

import {
  decryptSecretText,
  encryptSecretText,
  escapeHtml,
  htmlResponse,
  jsonResponse,
  pkceChallengeS256,
  randomToken,
  safeEqual,
  sha256Hex,
  signJwt,
  verifyJwt,
} from "./util.ts";

export interface Env {
  DB: D1Database;
  SYNC: DurableObjectNamespace;
  SESSION_SECRET?: string;
  DEV_AUTH_ENABLED?: string;
  GITHUB_CLIENT_ID?: string;
  GITHUB_CLIENT_SECRET?: string;
  RESEND_API_KEY?: string;
  EMAIL_FROM?: string;
}

export interface AuthContext {
  userId: string;
  sessionId: string;
  deviceId: string;
}

const ACCESS_TTL_SECS = 3600;
const REFRESH_TTL_MS = 30 * 24 * 3600 * 1000;
const REFRESH_GRACE_MS = 60 * 1000;
const CODE_TTL_MS = 10 * 60 * 1000;
const WEB_SESSION_TTL_MS = 30 * 24 * 3600 * 1000;
const HANDOFF_ALPHABET = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const GH_NONCE_COOKIE = "djg_gh_nonce";

let lastCleanupAt = 0;

function isLoopbackHost(url: URL): boolean {
  return (
    url.hostname === "127.0.0.1" ||
    url.hostname === "localhost" ||
    url.hostname === "::1" ||
    url.hostname === "[::1]"
  );
}

function isDev(env: Env, url: URL): boolean {
  return env.DEV_AUTH_ENABLED === "1" && isLoopbackHost(url);
}

function secretOf(env: Env, url: URL): string | null {
  if (env.SESSION_SECRET && env.SESSION_SECRET.length >= 32) return env.SESSION_SECRET;
  if (isDev(env, url)) return "local-dev-only-secret-not-for-production";
  return null;
}

function emailEnabled(env: Env, url: URL): boolean {
  return Boolean(env.RESEND_API_KEY) || isDev(env, url);
}

function makeHandoffCode(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(8));
  let out = "";
  for (let i = 0; i < 8; i++) out += HANDOFF_ALPHABET[bytes[i] % HANDOFF_ALPHABET.length];
  return out;
}

function normalizeHandoff(code: string): string {
  return code.trim().toUpperCase().replace(/[\s-]/g, "");
}

function urlEncode(s: string): string {
  return encodeURIComponent(s);
}

function redirectUriAllowed(redirectUri: string): boolean {
  try {
    const u = new URL(redirectUri);
    return (
      u.protocol === "http:" &&
      (u.hostname === "127.0.0.1" || u.hostname === "localhost") &&
      u.pathname === "/callback" &&
      !u.username &&
      !u.password &&
      !u.hash
    );
  } catch {
    return false;
  }
}

function clientIdAllowed(clientId: string): boolean {
  return /^[A-Za-z0-9._-]{1,64}$/.test(clientId);
}

function reqIdAllowed(reqId: string): boolean {
  return /^[A-Za-z0-9_-]{8,64}$/.test(reqId);
}

function cookieValue(request: Request, name: string): string | null {
  const raw = request.headers.get("cookie") || "";
  for (const part of raw.split(";")) {
    const [k, ...rest] = part.trim().split("=");
    if (k === name) return rest.join("=");
  }
  return null;
}

function makeCookie(name: string, token: string, request: Request, maxAge: number, path = "/"): string {
  const secure = new URL(request.url).protocol === "https:" ? "; Secure" : "";
  return `${name}=${token}; Path=${path}; HttpOnly; SameSite=Lax; Max-Age=${maxAge}${secure}`;
}

function clientIp(request: Request): string {
  return (request.headers.get("CF-Connecting-IP") || "local").slice(0, 64);
}

async function checkRateLimit(env: Env, bucket: string, max: number, windowMs: number): Promise<boolean> {
  const now = Date.now();
  const row = await env.DB.prepare(
    `INSERT INTO rate_limits (bucket, count, reset_at) VALUES (?, 1, ?)
     ON CONFLICT(bucket) DO UPDATE SET
       count = CASE WHEN reset_at > ? THEN count + 1 ELSE 1 END,
       reset_at = CASE WHEN reset_at > ? THEN reset_at ELSE ? END
     RETURNING count`,
  )
    .bind(bucket.slice(0, 200), now + windowMs, now, now, now + windowMs)
    .first<{ count: number }>();
  return (row?.count ?? max + 1) <= max;
}

async function maybeCleanup(env: Env): Promise<void> {
  const now = Date.now();
  if (now - lastCleanupAt < 6 * 3600 * 1000) return;
  lastCleanupAt = now;
  try {
    await env.DB.batch([
      env.DB.prepare("DELETE FROM web_sessions WHERE expires_at <= ?").bind(now),
      env.DB.prepare("DELETE FROM pending_oauth WHERE expires_at <= ?").bind(now),
      env.DB.prepare("DELETE FROM oauth_states WHERE expires_at <= ?").bind(now),
      env.DB.prepare("DELETE FROM auth_codes WHERE expires_at <= ?").bind(now - 3600_000),
      env.DB.prepare("DELETE FROM handoff_codes WHERE expires_at <= ? OR (used_at IS NOT NULL AND used_at <= ?)").bind(now, now - 3600_000),
      env.DB.prepare("DELETE FROM email_codes WHERE expires_at <= ?").bind(now),
      env.DB.prepare("DELETE FROM sessions WHERE expires_at <= ? OR (revoked_at IS NOT NULL AND revoked_at <= ?)").bind(now, now - 7 * 86400_000),
      env.DB.prepare("DELETE FROM rate_limits WHERE reset_at <= ?").bind(now - 86400_000),
    ]);
  } catch {
    // 清理失败不影响请求主流程
  }
}

function sameOriginAllowed(request: Request, url: URL): boolean {
  const secFetchSite = request.headers.get("sec-fetch-site");
  if (secFetchSite && secFetchSite !== "same-origin" && secFetchSite !== "none") {
    return false;
  }
  const origin = request.headers.get("origin");
  if (origin && origin !== url.origin) {
    return false;
  }
  return true;
}

async function webCsrfToken(env: Env, request: Request): Promise<string> {
  const webToken = cookieValue(request, "djg_web");
  const secret = secretOf(env, new URL(request.url));
  if (!webToken || !secret) return "";
  return (await sha256Hex(`csrf:${secret}:${webToken}`)).slice(0, 32);
}

async function verifyWebCsrf(env: Env, request: Request, provided: string): Promise<boolean> {
  if (!provided) return false;
  const expected = await webCsrfToken(env, request);
  return Boolean(expected) && safeEqual(expected, provided);
}

async function createWebSession(env: Env, userId: string, request: Request): Promise<string> {
  const token = randomToken(32);
  const hash = await sha256Hex(token);
  const now = Date.now();
  await env.DB.prepare("INSERT INTO web_sessions (token_hash, user_id, expires_at, created_at) VALUES (?, ?, ?, ?)")
    .bind(hash, userId, now + WEB_SESSION_TTL_MS, now)
    .run();
  return makeCookie("djg_web", token, request, WEB_SESSION_TTL_MS / 1000);
}

async function getWebUserId(env: Env, request: Request): Promise<string | null> {
  const token = cookieValue(request, "djg_web");
  if (!token || token.length > 128) return null;
  const hash = await sha256Hex(token);
  const row = await env.DB.prepare("SELECT user_id, expires_at FROM web_sessions WHERE token_hash = ?")
    .bind(hash)
    .first<{ user_id: string; expires_at: number }>();
  if (!row || row.expires_at <= Date.now()) return null;
  return row.user_id;
}

async function findOrCreateUser(env: Env, provider: string, subject: string, email: string | null, name: string | null): Promise<string> {
  const cleanEmail = email ? email.trim().toLowerCase().slice(0, 200) : null;
  const cleanName = name ? name.slice(0, 120) : null;
  const existing = await env.DB.prepare("SELECT user_id FROM identities WHERE provider = ? AND subject = ?")
    .bind(provider, subject)
    .first<{ user_id: string }>();
  if (existing) {
    if (cleanName) {
      await env.DB.prepare("UPDATE users SET name = COALESCE(NULLIF(name, ''), ?) WHERE id = ?").bind(cleanName, existing.user_id).run();
    }
    return existing.user_id;
  }

  const findByEmail = async (): Promise<string | null> => {
    if (!cleanEmail) return null;
    const row = await env.DB.prepare("SELECT id FROM users WHERE lower(email) = lower(?)").bind(cleanEmail).first<{ id: string }>();
    return row?.id || null;
  };
  const linkIdentity = async (userId: string): Promise<string> => {
    await env.DB.prepare("INSERT INTO identities (provider, subject, user_id) VALUES (?, ?, ?) ON CONFLICT(provider, subject) DO NOTHING")
      .bind(provider, subject, userId)
      .run();
    const linked = await env.DB.prepare("SELECT user_id FROM identities WHERE provider = ? AND subject = ?")
      .bind(provider, subject)
      .first<{ user_id: string }>();
    return linked?.user_id || userId;
  };

  const byEmail = await findByEmail();
  if (byEmail) return linkIdentity(byEmail);

  const id = randomToken(18);
  try {
    await env.DB.prepare("INSERT INTO users (id, email, name, created_at) VALUES (?, ?, ?, ?)")
      .bind(id, cleanEmail, cleanName, Date.now())
      .run();
  } catch (err) {
    // 并发同邮箱首次登录撞到唯一索引时改走已存在的用户再绑定 identity
    const racedEmail = await findByEmail();
    if (!racedEmail) throw err;
    return linkIdentity(racedEmail);
  }
  return linkIdentity(id);
}

function sanitizeDeviceId(raw: string | undefined): string {
  const v = (raw || "").trim();
  return /^[A-Za-z0-9._-]{8,80}$/.test(v) ? v : randomToken(12);
}

async function issueSession(
  env: Env,
  url: URL,
  userId: string,
  deviceName: string,
  platform: string,
  clientDeviceId?: string,
): Promise<Response> {
  const secret = secretOf(env, url);
  if (!secret) return jsonResponse({ error: "server_misconfigured", error_description: "SESSION_SECRET is not configured (min 32 chars)" }, 500);
  const now = Date.now();
  const sessionId = randomToken(18);
  const deviceId = sanitizeDeviceId(clientDeviceId);
  const rt = randomToken(32);
  const rtHash = await sha256Hex(rt);
  const rtEnc = await encryptSecretText(rt, secret);
  await env.DB.prepare(
    `INSERT INTO sessions (id, user_id, device_id, device_name, platform, refresh_enc, refresh_hash, expires_at, created_at, last_seen_at)
     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
  )
    .bind(sessionId, userId, deviceId, deviceName.slice(0, 80), platform.slice(0, 80), rtEnc, rtHash, now + REFRESH_TTL_MS, now, now)
    .run();
  const access = await signJwt(
    { sub: userId, sid: sessionId, did: deviceId, exp: Math.floor((now + ACCESS_TTL_SECS * 1000) / 1000) },
    secret,
  );
  return jsonResponse({
    access_token: access,
    token_type: "Bearer",
    expires_in: ACCESS_TTL_SECS,
    refresh_token: rt,
  });
}

export async function requireAuth(env: Env, request: Request): Promise<AuthContext | null> {
  const secret = secretOf(env, new URL(request.url));
  if (!secret) return null;
  const header = request.headers.get("authorization") || "";
  if (!header.startsWith("Bearer ")) return null;
  const token = header.slice(7).trim();
  if (!token || token.length > 4096) return null;
  const payload = await verifyJwt(token, secret);
  if (!payload || typeof payload.sub !== "string" || typeof payload.sid !== "string") return null;
  const now = Date.now();
  const row = await env.DB.prepare(
    "SELECT id, user_id, device_id, revoked_at, expires_at, last_seen_at FROM sessions WHERE id = ? AND user_id = ?",
  )
    .bind(payload.sid, payload.sub)
    .first<{ id: string; user_id: string; device_id: string; revoked_at: number | null; expires_at: number; last_seen_at: number }>();
  if (!row || row.revoked_at !== null || row.expires_at <= now) return null;
  if (typeof payload.did === "string" && payload.did !== row.device_id) return null;
  if (now - row.last_seen_at > 60_000) {
    await env.DB.prepare("UPDATE sessions SET last_seen_at = ? WHERE id = ?").bind(now, row.id).run();
  }
  return { userId: row.user_id, sessionId: row.id, deviceId: row.device_id };
}

function pageShell(title: string, inner: string): string {
  return `<!doctype html><html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>${escapeHtml(title)} · Dajieguo</title>
<style>
body{font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif;background:#f6f7f9;color:#1d2129;margin:0;display:flex;justify-content:center;padding:48px 16px}
main{background:#fff;max-width:480px;width:100%;border-radius:14px;padding:32px;box-shadow:0 6px 28px rgba(0,0,0,.08)}
h1{font-size:20px;margin:0 0 16px}p{color:#4e5969;line-height:1.6;font-size:14px}
input[type=email],input[type=text]{width:100%;box-sizing:border-box;padding:11px 12px;border:1px solid #d8dce3;border-radius:8px;font-size:16px;margin:8px 0 14px;letter-spacing:.04em}
button,.btn{display:inline-block;background:#245bdb;color:#fff;border:0;border-radius:8px;padding:11px 18px;font-size:15px;text-decoration:none;cursor:pointer;margin:4px 0}
.btn.secondary{background:#eef1f6;color:#1d2129}.code{font-size:30px;letter-spacing:.18em;font-family:ui-monospace,monospace;background:#f2f4f8;padding:12px 16px;border-radius:8px;text-align:center;margin:14px 0;user-select:all}
.err{color:#c9302c;font-size:13px}
</style></head><body><main>${inner}</main></body></html>`;
}

async function parseBody(request: Request): Promise<{ data: Record<string, string>; wantsJson: boolean }> {
  const ct = request.headers.get("content-type") || "";
  if (ct.includes("application/json")) {
    const raw = (await request.json().catch(() => ({}))) as unknown;
    const out: Record<string, string> = {};
    // JSON 字面量 null / 原始值合法但无字段，直接当空表单处理，避免 Object.entries(null) 抛异常
    if (raw && typeof raw === "object") {
      for (const [k, v] of Object.entries(raw)) if (typeof v === "string" || typeof v === "number") out[k] = String(v);
    }
    return { data: out, wantsJson: true };
  }
  const text = await request.text();
  const sp = new URLSearchParams(text);
  const out: Record<string, string> = {};
  sp.forEach((v, k) => {
    out[k] = v;
  });
  return { data: out, wantsJson: false };
}

function renderLoginPage(
  pending: { req_id: string },
  env: Env,
  url: URL,
  errorText = "",
  email = "",
  showCodeInput = false,
  devCode = "",
): Response {
  const githubBtn =
    env.GITHUB_CLIENT_ID && env.GITHUB_CLIENT_SECRET
      ? `<p><a class="btn secondary" href="/auth/github/start?req_id=${urlEncode(pending.req_id)}">使用 GitHub 登录 / Sign in with GitHub</a></p>`
      : "";
  let emailPart = "";
  if (emailEnabled(env, url)) {
    emailPart = showCodeInput
      ? `<p>验证码已生成（${escapeHtml(email)}）/ Verification code for ${escapeHtml(email)}</p>
         <form method="post" action="/auth/email/verify">
           <input type="hidden" name="req_id" value="${escapeHtml(pending.req_id)}">
           <input type="hidden" name="email" value="${escapeHtml(email)}">
           <input type="text" name="code" inputmode="numeric" placeholder="6 位验证码 / 6-digit code" required autofocus>
           <button type="submit">验证并继续 / Verify</button>
         </form>${devCode ? `<p class="code">${escapeHtml(devCode)}</p>` : ""}`
      : `<form method="post" action="/auth/email/send">
           <input type="hidden" name="req_id" value="${escapeHtml(pending.req_id)}">
           <input type="email" name="email" placeholder="邮箱 / Email" required autofocus>
           <button type="submit">发送验证码 / Send code</button>
         </form>`;
  } else {
    emailPart = `<p class="err">邮箱登录暂未启用（未配置 RESEND_API_KEY）/ Email sign-in is not configured.</p>`;
  }
  return htmlResponse(
    pageShell(
      "登录大结果账号 / Sign in",
      `<h1>登录大结果账号</h1><p>登录仅用于在多台设备间同步你勾选的配置；不登录也能完整使用全部功能。<br>Sign in only to sync selected settings. Dajieguo works fully without an account.</p>${errorText ? `<p class="err">${escapeHtml(errorText)}</p>` : ""}${emailPart}${githubBtn}`,
    ),
  );
}

async function renderConfirmOAuthPage(env: Env, reqId: string, request: Request, url: URL): Promise<Response> {
  const userId = await getWebUserId(env, request);
  if (!userId) {
    const row = reqIdAllowed(reqId)
      ? await env.DB.prepare("SELECT req_id FROM pending_oauth WHERE req_id = ? AND expires_at > ?")
          .bind(reqId, Date.now())
          .first<{ req_id: string }>()
      : null;
    if (!row) return htmlResponse(pageShell("链接已过期", "<h1>登录链接已过期</h1><p>请回到应用重新点击「登录」。</p>"), 400);
    return renderLoginPage(row, env, url);
  }
  const pending = await env.DB.prepare(
    "SELECT req_id, client_id, redirect_uri FROM pending_oauth WHERE req_id = ? AND expires_at > ?",
  )
    .bind(reqId, Date.now())
    .first<{ req_id: string; client_id: string; redirect_uri: string }>();
  if (!pending || !redirectUriAllowed(pending.redirect_uri)) {
    return htmlResponse(pageShell("请求无效", "<h1>授权请求无效或已过期</h1><p>请回到应用重新发起登录。</p>"), 400);
  }
  const csrf = await webCsrfToken(env, request);
  const targetOrigin = new URL(pending.redirect_uri).origin;
  return htmlResponse(
    pageShell(
      "确认授权 / Authorize",
      `<h1>确认授权大结果客户端</h1>
       <p>客户端标识 / Client: <code>${escapeHtml(pending.client_id)}</code></p>
       <p>回调地址 / Redirect: <code>${escapeHtml(targetOrigin)}</code></p>
       <p>确认后将生成一次性授权码并返回上述本地应用。</p>
       <form method="post" action="/oauth/continue">
         <input type="hidden" name="req_id" value="${escapeHtml(pending.req_id)}">
         <input type="hidden" name="csrf" value="${escapeHtml(csrf)}">
         <button class="btn" type="submit">确认并继续 / Authorize</button>
       </form>
       <form method="post" action="/auth/logout" style="margin-top:12px">
         <input type="hidden" name="csrf" value="${escapeHtml(csrf)}">
         <button class="btn secondary" type="submit">退出当前网页登录</button>
       </form>`,
    ),
  );
}

async function issueAuthorizedPage(env: Env, reqId: string, request: Request, formatJson: boolean): Promise<Response> {
  const userId = await getWebUserId(env, request);
  if (!userId) {
    return formatJson
      ? jsonResponse({ error: "unauthorized", message: "请先登录" }, 401)
      : htmlResponse(pageShell("请先登录", "<h1>请先登录</h1><p>请回到应用重新发起登录。</p>"), 401);
  }
  if (!(await checkRateLimit(env, `oauth-continue:${userId}`, 60, 10 * 60_000))) {
    return jsonResponse({ error: "too_many_requests", message: "请求太频繁，请稍后再试" }, 429);
  }
  const pending = await env.DB.prepare(
    "SELECT req_id, client_id, redirect_uri, code_challenge, state, expires_at FROM pending_oauth WHERE req_id = ? AND expires_at > ?",
  )
    .bind(reqId, Date.now())
    .first<{ req_id: string; client_id: string; redirect_uri: string; code_challenge: string; state: string; expires_at: number }>();
  if (!pending || !redirectUriAllowed(pending.redirect_uri)) {
    return htmlResponse(pageShell("请求无效", "<h1>授权请求无效或已过期</h1><p>请回到应用重新发起登录。</p>"), 400);
  }

  const code = randomToken(32);
  const codeHash = await sha256Hex(code);
  const now = Date.now();
  const handoff = makeHandoffCode();
  const handoffHash = await sha256Hex(handoff);
  await env.DB.batch([
    env.DB.prepare("UPDATE pending_oauth SET user_id = ? WHERE req_id = ?").bind(userId, reqId),
    env.DB.prepare(
      "INSERT INTO auth_codes (code_hash, user_id, client_id, redirect_uri, code_challenge, expires_at, used_at) VALUES (?, ?, ?, ?, ?, ?, NULL)",
    ).bind(codeHash, userId, pending.client_id, pending.redirect_uri, pending.code_challenge, now + CODE_TTL_MS),
    env.DB.prepare("INSERT INTO handoff_codes (code_hash, user_id, expires_at, used_at) VALUES (?, ?, ?, NULL)").bind(
      handoffHash,
      userId,
      now + CODE_TTL_MS,
    ),
  ]);

  const callbackUrl = new URL(pending.redirect_uri);
  callbackUrl.searchParams.set("code", code);
  callbackUrl.searchParams.set("state", pending.state);
  const callback = callbackUrl.toString();
  if (formatJson) {
    return jsonResponse({ code, state: pending.state, redirect_uri: pending.redirect_uri, handoff_code: handoff, callback });
  }
  return htmlResponse(
    pageShell(
      "授权完成 / Authorized",
      `<h1>已登录，即将返回大结果</h1>
       <p>点击下面按钮回到应用完成登录：</p>
       <p><a class="btn" href="${escapeHtml(callback)}">返回大结果继续 / Continue in Dajieguo</a></p>
       <p>如果按钮没有反应（例如应用开在另一台电脑上），请在应用的登录输入框里填入下面这串授权码（10 分钟内有效）：<br>If the button does not open the app, enter this code in Dajieguo (valid for 10 minutes):</p>
       <div class="code">${escapeHtml(handoff)}</div>`,
    ),
  );
}

export async function handleAuthRoutes(env: Env, request: Request, url: URL): Promise<Response | null> {
  await maybeCleanup(env);

  if (url.pathname === "/auth/config" && request.method === "GET") {
    return jsonResponse({ email_login: emailEnabled(env, url), github_login: Boolean(env.GITHUB_CLIENT_ID && env.GITHUB_CLIENT_SECRET) });
  }

  // ---- 登录页与授权页 ----
  if (url.pathname === "/oauth/authorize" && request.method === "GET") {
    if (!(await checkRateLimit(env, `authorize:${clientIp(request)}`, 60, 10 * 60_000))) {
      return htmlResponse(pageShell("请求太频繁", "<h1>请稍后再试</h1>"), 429);
    }
    const q = url.searchParams;
    const clientId = q.get("client_id") || "";
    const redirectUri = q.get("redirect_uri") || "";
    const challenge = q.get("code_challenge") || "";
    const method = q.get("code_challenge_method") || "";
    const state = q.get("state") || "";
    const responseType = q.get("response_type") || "";
    if (
      responseType !== "code" ||
      !clientIdAllowed(clientId) ||
      !redirectUriAllowed(redirectUri) ||
      !/^[A-Za-z0-9_-]{43,128}$/.test(challenge) ||
      method !== "S256" ||
      !state ||
      state.length > 200
    ) {
      return htmlResponse(pageShell("参数错误", "<h1>授权参数不正确</h1><p>仅支持带 S256 PKCE 的本地回环回调。请回到应用重新点击登录。</p>"), 400);
    }
    const reqId = randomToken(18);
    await env.DB.prepare(
      "INSERT INTO pending_oauth (req_id, client_id, redirect_uri, code_challenge, state, expires_at, user_id) VALUES (?, ?, ?, ?, ?, ?, '')",
    )
      .bind(reqId, clientId, redirectUri, challenge, state, Date.now() + CODE_TTL_MS)
      .run();
    const webUser = await getWebUserId(env, request);
    if (webUser) {
      const to = new URL("/oauth/continue", url.origin);
      to.searchParams.set("req_id", reqId);
      return Response.redirect(to.toString(), 302);
    }
    return renderLoginPage({ req_id: reqId }, env, url);
  }

  if (url.pathname === "/oauth/continue" && request.method === "GET") {
    return renderConfirmOAuthPage(env, url.searchParams.get("req_id") || "", request, url);
  }

  if (url.pathname === "/oauth/continue" && request.method === "POST") {
    if (!sameOriginAllowed(request, url)) {
      return jsonResponse({ error: "csrf_forbidden", message: "非同源请求已拒绝" }, 403);
    }
    const { data, wantsJson } = await parseBody(request);
    const csrf = data.csrf || request.headers.get("x-csrf-token") || "";
    if (!(await verifyWebCsrf(env, request, csrf))) {
      return jsonResponse({ error: "csrf_forbidden", message: "授权校验已失效，请刷新页面重试" }, 403);
    }
    const formatJson = wantsJson || url.searchParams.get("format") === "json";
    return issueAuthorizedPage(env, data.req_id || url.searchParams.get("req_id") || "", request, formatJson);
  }

  // ---- 邮箱验证码 ----
  if (url.pathname === "/auth/email/send" && request.method === "POST") {
    if (!sameOriginAllowed(request, url)) {
      return jsonResponse({ error: "csrf_forbidden", message: "非同源请求已拒绝" }, 403);
    }
    if (!emailEnabled(env, url)) return jsonResponse({ error: "email_not_configured", message: "邮箱登录暂未配置，请使用其他方式" }, 503);
    const { data, wantsJson } = await parseBody(request);
    const email = (data.email || "").trim().toLowerCase();
    const reqId = data.req_id || "";
    if (!/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(email) || email.length > 200) {
      return wantsJson
        ? jsonResponse({ error: "invalid_email", message: "邮箱格式不正确" }, 400)
        : renderLoginPage({ req_id: reqId }, env, url, "邮箱格式不正确");
    }
    if (!(await checkRateLimit(env, `email-send-ip:${clientIp(request)}`, 30, 10 * 60_000))) {
      return wantsJson
        ? jsonResponse({ error: "too_many_requests", message: "发送太频繁，请稍后再试" }, 429)
        : renderLoginPage({ req_id: reqId }, env, url, "发送太频繁，请稍后再试");
    }
    if (
      !(await checkRateLimit(env, `email-send-addr:${email}`, 10, 60 * 60_000)) ||
      !(await checkRateLimit(env, `email-send-addr-day:${email}`, 20, 24 * 60 * 60_000))
    ) {
      return wantsJson
        ? jsonResponse({ error: "too_many_requests", message: "该邮箱发送次数已达上限，请稍后再试" }, 429)
        : renderLoginPage({ req_id: reqId }, env, url, "该邮箱发送次数已达上限，请稍后再试", email);
    }
    const now = Date.now();
    const codeNum = (crypto.getRandomValues(new Uint32Array(1))[0] % 900000) + 100000;
    const finalCode = String(codeNum);
    const hash = await sha256Hex(`${email}:${finalCode}`);
    const claimed = await env.DB.prepare(
      `INSERT INTO email_codes (email, code_hash, expires_at, attempts, created_at) VALUES (?, ?, ?, 0, ?)
       ON CONFLICT(email) DO UPDATE SET code_hash = excluded.code_hash, expires_at = excluded.expires_at, attempts = 0, created_at = excluded.created_at
       WHERE email_codes.created_at <= ? RETURNING email`,
    )
      .bind(email, hash, now + CODE_TTL_MS, now, now - 30_000)
      .first<{ email: string }>();
    if (!claimed) {
      return wantsJson
        ? jsonResponse({ error: "too_many_requests", message: "发送太频繁，请 30 秒后再试" }, 429)
        : renderLoginPage({ req_id: reqId }, env, url, "发送太频繁，请 30 秒后再试", email, true);
    }

    let sent = false;
    if (env.RESEND_API_KEY) {
      const isOfficialHost = url.hostname === "dajieguo.dev" || url.hostname.endsWith(".dajieguo.dev");
      const emailFrom = (env.EMAIL_FROM || "").trim() || (isOfficialHost ? "Dajieguo <login@dajieguo.dev>" : "");
      if (!emailFrom) {
        if (!isDev(env, url)) {
          await env.DB.prepare("DELETE FROM email_codes WHERE email = ? AND code_hash = ?").bind(email, hash).run();
          return wantsJson
            ? jsonResponse(
                {
                  error: "email_from_not_configured",
                  message: "已配置 RESEND_API_KEY，但未设置已在 Resend 验证的发件人 EMAIL_FROM",
                },
                503,
              )
            : renderLoginPage({ req_id: reqId }, env, url, "服务未配置发件人地址 EMAIL_FROM，请联系管理员");
        }
      } else {
        const res = await fetch("https://api.resend.com/emails", {
          method: "POST",
          headers: { authorization: `Bearer ${env.RESEND_API_KEY}`, "content-type": "application/json" },
          body: JSON.stringify({
            from: emailFrom,
            to: [email],
            subject: `${finalCode} 是大结果的登录验证码 / Your Dajieguo sign-in code`,
            text: `你的登录验证码是 ${finalCode}（10 分钟内有效）。\nYour verification code is ${finalCode} (valid for 10 minutes).`,
          }),
        });
        sent = res.ok;
        if (!res.ok && !isDev(env, url)) {
          await env.DB.prepare("DELETE FROM email_codes WHERE email = ? AND code_hash = ?").bind(email, hash).run();
          return wantsJson
            ? jsonResponse({ error: "email_send_failed", message: "验证码邮件发送失败，请稍后重试" }, 502)
            : renderLoginPage({ req_id: reqId }, env, url, "验证码邮件发送失败，请稍后重试");
        }
      }
    }
    const devCode = isDev(env, url) ? finalCode : "";
    if (wantsJson) {
      return jsonResponse({ ok: true, sent, ...(devCode ? { dev_code: devCode } : {}) });
    }
    return renderLoginPage({ req_id: reqId }, env, url, "", email, true, devCode);
  }

  if (url.pathname === "/auth/email/verify" && request.method === "POST") {
    if (!sameOriginAllowed(request, url)) {
      return jsonResponse({ error: "csrf_forbidden", message: "非同源请求已拒绝" }, 403);
    }
    if (!emailEnabled(env, url)) return jsonResponse({ error: "email_not_configured", message: "邮箱登录暂未配置" }, 503);
    const { data, wantsJson } = await parseBody(request);
    if (!(await checkRateLimit(env, `email-verify:${clientIp(request)}`, 30, 10 * 60_000))) {
      return wantsJson ? jsonResponse({ error: "too_many_requests" }, 429) : renderLoginPage({ req_id: data.req_id || "" }, env, url, "尝试太频繁，请稍后再试");
    }
    const email = (data.email || "").trim().toLowerCase();
    const code = (data.code || "").trim();
    const reqId = data.req_id || "";
    const row = await env.DB.prepare("SELECT code_hash, expires_at, attempts FROM email_codes WHERE email = ?")
      .bind(email)
      .first<{ code_hash: string; expires_at: number; attempts: number }>();
    const now = Date.now();
    if (!row || row.expires_at <= now || row.attempts >= 5) {
      return wantsJson
        ? jsonResponse({ error: "invalid_grant", error_description: "验证码已过期或不存在" }, 400)
        : renderLoginPage({ req_id: reqId }, env, url, "验证码已过期，请重新发送");
    }
    const hash = await sha256Hex(`${email}:${code}`);
    if (!safeEqual(hash, row.code_hash)) {
      await env.DB.prepare("UPDATE email_codes SET attempts = attempts + 1 WHERE email = ? AND code_hash = ? AND attempts < 5")
        .bind(email, row.code_hash)
        .run();
      return wantsJson
        ? jsonResponse({ error: "invalid_grant", error_description: "验证码不正确" }, 400)
        : renderLoginPage({ req_id: reqId }, env, url, "验证码不正确");
    }
    // 原子消费验证码：并发重复提交只有一个请求能拿到 RETURNING 行并登录
    const consumed = await env.DB.prepare(
      "DELETE FROM email_codes WHERE email = ? AND code_hash = ? AND attempts < 5 AND expires_at > ? RETURNING email",
    )
      .bind(email, hash, now)
      .first<{ email: string }>();
    if (!consumed) {
      return wantsJson ? jsonResponse({ error: "invalid_grant", error_description: "验证码已被使用或失效" }, 400) : renderLoginPage({ req_id: reqId }, env, url, "验证码已失效，请重新发送");
    }
    const userId = await findOrCreateUser(env, "email", email, email, null);
    const cookie = await createWebSession(env, userId, request);
    if (wantsJson) {
      return jsonResponse({ ok: true }, 200, { "set-cookie": cookie });
    }
    const pendingOk = reqIdAllowed(reqId)
      ? await env.DB.prepare("SELECT req_id FROM pending_oauth WHERE req_id = ? AND expires_at > ?")
          .bind(reqId, Date.now())
          .first<{ req_id: string }>()
      : null;
    const target = pendingOk ? `/oauth/continue?req_id=${urlEncode(reqId)}` : "/auth/code";
    return new Response(null, { status: 302, headers: { location: new URL(target, url.origin).toString(), "set-cookie": cookie } });
  }

  // ---- GitHub OAuth ----
  if (url.pathname === "/auth/github/start" && request.method === "GET") {
    if (!env.GITHUB_CLIENT_ID || !env.GITHUB_CLIENT_SECRET) {
      return htmlResponse(pageShell("未配置 GitHub 登录", "<h1>暂未开启 GitHub 登录</h1><p>请使用邮箱验证码登录。</p>"), 400);
    }
    if (!(await checkRateLimit(env, `gh-start:${clientIp(request)}`, 30, 10 * 60_000))) {
      return htmlResponse(pageShell("请求太频繁", "<h1>请稍后再试</h1>"), 429);
    }
    const reqId = url.searchParams.get("req_id") || "";
    if (reqId) {
      const validReq = await env.DB.prepare("SELECT req_id FROM pending_oauth WHERE req_id = ? AND expires_at > ?")
        .bind(reqId, Date.now())
        .first<{ req_id: string }>();
      if (!validReq) return htmlResponse(pageShell("请求已过期", "<h1>登录链接已过期</h1><p>请回到应用重新点击登录。</p>"), 400);
    }
    const state = randomToken(24);
    const browserNonce = randomToken(24);
    const nonceHash = await sha256Hex(browserNonce);
    await env.DB.prepare("INSERT INTO oauth_states (state, req_id, nonce_hash, expires_at) VALUES (?, ?, ?, ?)")
      .bind(state, reqId, nonceHash, Date.now() + CODE_TTL_MS)
      .run();
    const cb = `${url.origin}/auth/github/callback`;
    const gh = new URL("https://github.com/login/oauth/authorize");
    gh.searchParams.set("client_id", env.GITHUB_CLIENT_ID);
    gh.searchParams.set("redirect_uri", cb);
    gh.searchParams.set("state", state);
    gh.searchParams.set("scope", "read:user user:email");
    return new Response(null, {
      status: 302,
      headers: {
        location: gh.toString(),
        "set-cookie": makeCookie(GH_NONCE_COOKIE, browserNonce, request, 600, "/auth/github"),
        "cache-control": "no-store",
      },
    });
  }

  if (url.pathname === "/auth/github/callback" && request.method === "GET") {
    const clearNonce = makeCookie(GH_NONCE_COOKIE, "", request, 0, "/auth/github");
    const failPage = (title: string, msg: string, status = 400) =>
      htmlResponse(pageShell(title, `<h1>${escapeHtml(title)}</h1><p>${escapeHtml(msg)}</p>`), status, { "set-cookie": clearNonce });
    if (!env.GITHUB_CLIENT_ID || !env.GITHUB_CLIENT_SECRET) return failPage("暂未开启 GitHub 登录", "请使用其他登录方式");
    const state = url.searchParams.get("state") || "";
    const code = url.searchParams.get("code") || "";
    const cookieNonce = cookieValue(request, GH_NONCE_COOKIE) || "";
    if (!state || !code || !cookieNonce || state.length > 128 || code.length > 512) return failPage("登录失效", "GitHub 登录状态无效");
    const stRow = await env.DB.prepare("SELECT req_id, nonce_hash, expires_at FROM oauth_states WHERE state = ?")
      .bind(state)
      .first<{ req_id: string; nonce_hash: string; expires_at: number }>();
    if (!stRow || stRow.expires_at <= Date.now() || !safeEqual(await sha256Hex(cookieNonce), stRow.nonce_hash)) {
      return failPage("登录失效", "GitHub 登录状态与当前浏览器不匹配或已过期，请回到应用重新点击登录。");
    }
    const claimedState = await env.DB.prepare("DELETE FROM oauth_states WHERE state = ? AND nonce_hash = ? RETURNING req_id")
      .bind(state, stRow.nonce_hash)
      .first<{ req_id: string }>();
    if (!claimedState) return failPage("登录失效", "GitHub 登录状态已被使用");

    const tokenRes = await fetch("https://github.com/login/oauth/access_token", {
      method: "POST",
      headers: { accept: "application/json", "content-type": "application/json", "user-agent": "dajieguo-account" },
      body: JSON.stringify({ client_id: env.GITHUB_CLIENT_ID, client_secret: env.GITHUB_CLIENT_SECRET, code }),
    });
    const tokenJson = (await tokenRes.json().catch(() => null)) as { access_token?: string } | null;
    if (!tokenJson || typeof tokenJson !== "object" || !tokenJson.access_token) {
      return failPage("GitHub 登录失败", "GitHub 授权未完成，请回到应用重试或使用邮箱验证码登录。");
    }
    const ghHeaders = { authorization: `Bearer ${tokenJson.access_token}`, accept: "application/vnd.github+json", "user-agent": "dajieguo-account" };
    const userRes = await fetch("https://api.github.com/user", { headers: ghHeaders });
    if (!userRes.ok) return failPage("GitHub 读取失败", "无法读取 GitHub 用户资料", 502);
    const ghUser = (await userRes.json().catch(() => null)) as { id?: number; login?: string } | null;
    if (!ghUser || typeof ghUser !== "object" || typeof ghUser.id !== "number" || !Number.isSafeInteger(ghUser.id)) {
      return failPage("GitHub 读取失败", "GitHub 用户标识无效", 502);
    }
    // 只信 /user/emails 里 verified=true 的邮箱；/user 上的公开 email 未保证已验证，不能用于合并账号
    const emRes = await fetch("https://api.github.com/user/emails", { headers: ghHeaders });
    if (!emRes.ok) return failPage("GitHub 读取失败", "无法读取 GitHub 已验证邮箱", 502);
    const rawEmails: unknown = await emRes.json().catch(() => null);
    const emails: Array<{ email?: string; primary?: boolean; verified?: boolean }> = Array.isArray(rawEmails) ? rawEmails : [];
    const email =
      emails.find((e) => e && typeof e === "object" && e.primary && e.verified && typeof e.email === "string" && e.email)?.email ||
      emails.find((e) => e && typeof e === "object" && e.verified && typeof e.email === "string" && e.email)?.email ||
      "";
    if (!email) return failPage("GitHub 邮箱未验证", "GitHub 账号没有已验证邮箱，无法安全登录或合并账号。");
    const userId = await findOrCreateUser(env, "github", String(ghUser.id), email, ghUser.login || null);
    const cookie = await createWebSession(env, userId, request);
    const target = claimedState.req_id ? `/oauth/continue?req_id=${urlEncode(claimedState.req_id)}` : "/auth/code";
    const headers = new Headers({ location: new URL(target, url.origin).toString(), "cache-control": "no-store" });
    headers.append("set-cookie", cookie);
    headers.append("set-cookie", clearNonce);
    return new Response(null, { status: 302, headers });
  }

  // 已登录用户在网页手动获取一次性授权码（GET 仅展示确认页，不产生签发副作用）
  if (url.pathname === "/auth/code" && request.method === "GET") {
    const userId = await getWebUserId(env, request);
    if (!userId) return htmlResponse(pageShell("请先登录", "<h1>请先登录</h1><p>登录后即可在这里查看手动授权码。</p>"), 401);
    const csrf = await webCsrfToken(env, request);
    if (url.searchParams.get("format") === "json") {
      return jsonResponse({ csrf });
    }
    return htmlResponse(
      pageShell(
        "手动授权码 / Sign-in code",
        `<h1>客户端手动授权码</h1><p>点击下面按钮生成 10 分钟有效的一次性授权码，在「账号与同步 → 使用授权码登录」中输入：</p>
         <form method="post" action="/auth/code/mint">
           <input type="hidden" name="csrf" value="${escapeHtml(csrf)}">
           <button class="btn" type="submit">生成授权码 / Generate code</button>
         </form>
         <form method="post" action="/auth/logout" style="margin-top:12px">
           <input type="hidden" name="csrf" value="${escapeHtml(csrf)}">
           <button class="btn secondary" type="submit">退出当前网页登录</button>
         </form>`,
      ),
    );
  }

  if (url.pathname === "/auth/code/mint" && request.method === "POST") {
    if (!sameOriginAllowed(request, url)) {
      return jsonResponse({ error: "csrf_forbidden", message: "非同源请求已拒绝" }, 403);
    }
    const userId = await getWebUserId(env, request);
    if (!userId) return htmlResponse(pageShell("请先登录", "<h1>请先登录</h1><p>登录后即可在这里查看手动授权码。</p>"), 401);
    const { data, wantsJson } = await parseBody(request);
    const csrf = data.csrf || request.headers.get("x-csrf-token") || "";
    if (!(await verifyWebCsrf(env, request, csrf))) {
      return jsonResponse({ error: "csrf_forbidden", message: "请求校验已失效，请刷新页面重试" }, 403);
    }
    if (!(await checkRateLimit(env, `mint-code:${userId}`, 30, 10 * 60_000))) {
      return htmlResponse(pageShell("请求太频繁", "<h1>请稍后再获取新授权码</h1>"), 429);
    }
    const code = makeHandoffCode();
    await env.DB.prepare("INSERT INTO handoff_codes (code_hash, user_id, expires_at, used_at) VALUES (?, ?, ?, NULL)")
      .bind(await sha256Hex(code), userId, Date.now() + CODE_TTL_MS)
      .run();
    if (wantsJson || url.searchParams.get("format") === "json") return jsonResponse({ code });
    return htmlResponse(
      pageShell(
        "手动授权码 / Sign-in code",
        `<h1>客户端手动授权码</h1><p>在 10 分钟内在「账号与同步 → 使用授权码登录」输入下面这串码：</p><div class="code">${escapeHtml(code)}</div>
         <form method="post" action="/auth/logout">
           <input type="hidden" name="csrf" value="${escapeHtml(csrf)}">
           <button class="btn secondary" type="submit">退出当前网页登录</button>
         </form>`,
      ),
    );
  }

  if (url.pathname === "/auth/code" && request.method === "POST") {
    if (!(await checkRateLimit(env, `redeem-code:${clientIp(request)}`, 30, 10 * 60_000))) {
      return jsonResponse({ error: "too_many_requests", error_description: "尝试太频繁，请稍后再试" }, 429);
    }
    const { data } = await parseBody(request);
    const code = normalizeHandoff(data.code || "");
    if (!code || code.length > 32) return jsonResponse({ error: "invalid_grant", error_description: "授权码格式不正确" }, 400);
    const hash = await sha256Hex(code);
    const now = Date.now();
    const claimed = await env.DB.prepare(
      "UPDATE handoff_codes SET used_at = ? WHERE code_hash = ? AND used_at IS NULL AND expires_at > ? RETURNING user_id",
    )
      .bind(now, hash, now)
      .first<{ user_id: string }>();
    if (!claimed) {
      await new Promise((r) => setTimeout(r, 250));
      return jsonResponse({ error: "invalid_grant", error_description: "授权码无效或已使用" }, 400);
    }
    return issueSession(env, url, claimed.user_id, data.device_name || "Dajieguo", data.platform || "", data.device_id);
  }

  // ---- 标准 OAuth token 接口（授权码 PKCE 与 refresh token 轮换 + 60s 宽限） ----
  if (url.pathname === "/oauth/token" && request.method === "POST") {
    if (!(await checkRateLimit(env, `token:${clientIp(request)}`, 600, 10 * 60_000))) {
      return jsonResponse({ error: "too_many_requests" }, 429);
    }
    const { data: sp } = await parseBody(request);
    const grant = sp.grant_type || "";
    const clientId = sp.client_id || "";
    const secret = secretOf(env, url);
    if (!secret) return jsonResponse({ error: "server_misconfigured" }, 500);

    if (grant === "authorization_code") {
      const code = sp.code || "";
      const redirectUri = sp.redirect_uri || "";
      const verifier = sp.code_verifier || "";
      if (!code || code.length > 256 || !clientIdAllowed(clientId) || !redirectUriAllowed(redirectUri) || !/^[A-Za-z0-9._~-]{43,128}$/.test(verifier)) {
        return jsonResponse({ error: "invalid_grant", error_description: "参数不完整或不正确" }, 400);
      }
      const codeHash = await sha256Hex(code);
      const now = Date.now();
      const row = await env.DB.prepare(
        "SELECT user_id, client_id, redirect_uri, code_challenge, expires_at, used_at FROM auth_codes WHERE code_hash = ?",
      )
        .bind(codeHash)
        .first<{ user_id: string; client_id: string; redirect_uri: string; code_challenge: string; expires_at: number; used_at: number | null }>();
      if (!row || row.used_at !== null || row.expires_at <= now) {
        return jsonResponse({ error: "invalid_grant", error_description: "授权码无效或已过期" }, 400);
      }
      const claim = await env.DB.prepare("UPDATE auth_codes SET used_at = ? WHERE code_hash = ? AND used_at IS NULL AND expires_at > ?")
        .bind(now, codeHash, now)
        .run();
      if (Number(claim.meta?.changes ?? 0) !== 1) {
        return jsonResponse({ error: "invalid_grant", error_description: "授权码已被使用" }, 400);
      }
      const challenge = await pkceChallengeS256(verifier);
      if (!safeEqual(challenge, row.code_challenge) || row.redirect_uri !== redirectUri || row.client_id !== clientId) {
        return jsonResponse({ error: "invalid_grant", error_description: "PKCE 或客户端校验失败" }, 400);
      }
      return issueSession(env, url, row.user_id, sp.device_name || "Dajieguo", sp.platform || "", sp.device_id);
    }

    if (grant === "refresh_token") {
      const rt = sp.refresh_token || "";
      if (!rt || rt.length > 256 || (clientId && !clientIdAllowed(clientId))) return jsonResponse({ error: "invalid_grant" }, 400);
      const now = Date.now();
      const rtHash = await sha256Hex(rt);
      const byCur = await env.DB.prepare(
        "SELECT id, user_id, device_id, revoked_at, expires_at FROM sessions WHERE refresh_hash = ?",
      )
        .bind(rtHash)
        .first<{ id: string; user_id: string; device_id: string; revoked_at: number | null; expires_at: number }>();
      if (byCur) {
        if (byCur.revoked_at !== null || byCur.expires_at <= now) return jsonResponse({ error: "invalid_grant" }, 400);
        const newRt = randomToken(32);
        const newHash = await sha256Hex(newRt);
        const newEnc = await encryptSecretText(newRt, secret);
        // 比较并交换（CAS）轮换：并发拿同一个旧 rt 刷新只有一个能换到新 rt，其余落入宽限分支拿到同一个新 rt
        const rotated = await env.DB.prepare(
          `UPDATE sessions SET prev_refresh_hash = ?, prev_expires_at = ?, refresh_hash = ?, refresh_enc = ?,
             expires_at = ?, last_seen_at = ? WHERE id = ? AND refresh_hash = ? AND revoked_at IS NULL AND expires_at > ?`,
        )
          .bind(rtHash, now + REFRESH_GRACE_MS, newHash, newEnc, now + REFRESH_TTL_MS, now, byCur.id, rtHash, now)
          .run();
        if (Number(rotated.meta?.changes ?? 0) === 1) {
          const access = await signJwt(
            { sub: byCur.user_id, sid: byCur.id, did: byCur.device_id, exp: Math.floor((now + ACCESS_TTL_SECS * 1000) / 1000) },
            secret,
          );
          return jsonResponse({ access_token: access, token_type: "Bearer", expires_in: ACCESS_TTL_SECS, refresh_token: newRt });
        }
      }
      // 宽限命中：返回当前已轮换的新 token，不二次轮换
      const byPrev = await env.DB.prepare(
        "SELECT id, user_id, device_id, revoked_at, expires_at, refresh_enc FROM sessions WHERE prev_refresh_hash = ? AND prev_expires_at > ?",
      )
        .bind(rtHash, now)
        .first<{ id: string; user_id: string; device_id: string; revoked_at: number | null; expires_at: number; refresh_enc: string }>();
      if (!byPrev || byPrev.revoked_at !== null || byPrev.expires_at <= now) {
        return jsonResponse({ error: "invalid_grant", error_description: "登录状态已失效，请重新登录" }, 400);
      }
      const currentRt = await decryptSecretText(byPrev.refresh_enc, secret);
      if (!currentRt) return jsonResponse({ error: "invalid_grant" }, 400);
      await env.DB.prepare("UPDATE sessions SET last_seen_at = ? WHERE id = ?").bind(now, byPrev.id).run();
      const access = await signJwt(
        { sub: byPrev.user_id, sid: byPrev.id, did: byPrev.device_id, exp: Math.floor((now + ACCESS_TTL_SECS * 1000) / 1000) },
        secret,
      );
      return jsonResponse({ access_token: access, token_type: "Bearer", expires_in: ACCESS_TTL_SECS, refresh_token: currentRt });
    }

    return jsonResponse({ error: "unsupported_grant_type" }, 400);
  }

  if (url.pathname === "/auth/logout" && request.method === "POST") {
    if (!sameOriginAllowed(request, url)) {
      return jsonResponse({ error: "csrf_forbidden", message: "非同源请求已拒绝" }, 403);
    }
    const { data } = await parseBody(request);
    const rt = data.refresh_token || "";
    const authCtx = await requireAuth(env, request);
    const webToken = cookieValue(request, "djg_web");
    // 仅靠 Cookie 登出时校验 CSRF Token（原生客户端携带 Bearer/refresh_token 不受影响）
    if (webToken && !rt && !authCtx) {
      const csrf = data.csrf || request.headers.get("x-csrf-token") || "";
      if (!(await verifyWebCsrf(env, request, csrf))) {
        return jsonResponse({ error: "csrf_forbidden", message: "请求校验已失效，请刷新页面重试" }, 403);
      }
    }
    const now = Date.now();
    if (rt && rt.length <= 256) {
      const hash = await sha256Hex(rt);
      await env.DB.prepare(
        "UPDATE sessions SET revoked_at = ? WHERE revoked_at IS NULL AND (refresh_hash = ? OR (prev_refresh_hash = ? AND prev_expires_at > ?))",
      )
        .bind(now, hash, hash, now)
        .run();
    }
    if (authCtx) {
      await env.DB.prepare("UPDATE sessions SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL").bind(now, authCtx.sessionId).run();
    }
    const headers = new Headers({ "content-type": "application/json; charset=utf-8", "cache-control": "no-store", "x-content-type-options": "nosniff" });
    if (webToken) {
      await env.DB.prepare("DELETE FROM web_sessions WHERE token_hash = ?").bind(await sha256Hex(webToken)).run();
      headers.append("set-cookie", makeCookie("djg_web", "", request, 0));
    }
    return new Response(JSON.stringify({ ok: true }), { status: 200, headers });
  }

  // ---- 需要 Bearer 鉴权的账号接口 ----
  if (url.pathname === "/api/me" && request.method === "GET") {
    const ctx = await requireAuth(env, request);
    if (!ctx) return jsonResponse({ error: "unauthorized", message: "登录状态无效" }, 401);
    const u = await env.DB.prepare("SELECT id, email, name FROM users WHERE id = ?")
      .bind(ctx.userId)
      .first<{ id: string; email: string | null; name: string | null }>();
    return jsonResponse({ user: { id: ctx.userId, email: u?.email || "", name: u?.name || "" } });
  }

  if (url.pathname === "/api/devices" && request.method === "GET") {
    const ctx = await requireAuth(env, request);
    if (!ctx) return jsonResponse({ error: "unauthorized", message: "登录状态无效" }, 401);
    const rows = await env.DB.prepare(
      "SELECT id, device_id, device_name, platform, last_seen_at FROM sessions WHERE user_id = ? AND revoked_at IS NULL AND expires_at > ? ORDER BY last_seen_at DESC LIMIT 200",
    )
      .bind(ctx.userId, Date.now())
      .all<{ id: string; device_id: string; device_name: string; platform: string; last_seen_at: number }>();
    const byDevice = new Map<string, { id: string; name: string; platform: string; last_seen_at: number; current: boolean; revoked: boolean }>();
    for (const r of rows.results || []) {
      const isCurrent = r.id === ctx.sessionId;
      const prev = byDevice.get(r.device_id);
      if (!prev) {
        byDevice.set(r.device_id, {
          id: r.device_id,
          name: r.device_name || "Dajieguo",
          platform: r.platform,
          last_seen_at: r.last_seen_at,
          current: isCurrent,
          revoked: false,
        });
      } else {
        prev.current = prev.current || isCurrent;
        if (isCurrent || r.last_seen_at > prev.last_seen_at) {
          prev.name = r.device_name || prev.name;
          prev.platform = r.platform || prev.platform;
          prev.last_seen_at = Math.max(prev.last_seen_at, r.last_seen_at);
        }
      }
    }
    return jsonResponse({ devices: Array.from(byDevice.values()).slice(0, 50) });
  }

  if (url.pathname === "/api/devices/revoke" && request.method === "POST") {
    const ctx = await requireAuth(env, request);
    if (!ctx) return jsonResponse({ error: "unauthorized", message: "登录状态无效" }, 401);
    const { data } = await parseBody(request);
    const target = (data.device_id || "").slice(0, 80);
    if (!target) return jsonResponse({ error: "invalid_device" }, 400);
    await env.DB.prepare("UPDATE sessions SET revoked_at = ? WHERE user_id = ? AND revoked_at IS NULL AND (device_id = ? OR id = ?)")
      .bind(Date.now(), ctx.userId, target, target)
      .run();
    const selfRow = await env.DB.prepare("SELECT revoked_at FROM sessions WHERE id = ?")
      .bind(ctx.sessionId)
      .first<{ revoked_at: number | null }>();
    return jsonResponse({ ok: true, current_revoked: selfRow?.revoked_at != null });
  }

  return null;
}
