// Dajieguo 账号与配置同步 Worker 入口（部署在 account.dajieguo.dev，独立于静态官网 Worker）。

import { UserSync } from "./do.ts";
import { handleAuthRoutes, requireAuth, type Env } from "./auth_flow.ts";
import { jsonResponse } from "./util.ts";

export { UserSync };

function queryIntParam(url: URL, name: string, fallback: number, min: number, max: number): number | null {
  const raw = url.searchParams.get(name);
  if (raw === null || raw === "") return fallback;
  if (!/^\d+$/.test(raw)) return null;
  const n = Number(raw);
  if (!Number.isSafeInteger(n) || n < min || n > max) return null;
  return n;
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);

    if (url.pathname === "/health" && request.method === "GET") {
      return jsonResponse({ ok: true, service: "dajieguo-account" });
    }

    const authHandled = await handleAuthRoutes(env, request, url);
    if (authHandled) return authHandled;

    if (url.pathname.startsWith("/sync/v1")) {
      const ctx = await requireAuth(env, request);
      if (!ctx) return jsonResponse({ error: "unauthorized", message: "请先登录账号" }, 401);
      const stub = env.SYNC.get(env.SYNC.idFromName(ctx.userId));

      if (url.pathname === "/sync/v1/pull" && (request.method === "GET" || request.method === "POST")) {
        const cursor = queryIntParam(url, "cursor", 0, 0, Number.MAX_SAFE_INTEGER);
        const limit = queryIntParam(url, "limit", 500, 1, 500);
        if (cursor === null || limit === null) return jsonResponse({ error: "bad_cursor" }, 400);
        return stub.fetch(
          new Request("https://do.internal/pull", {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ cursor, limit }),
          }),
        );
      }

      if (url.pathname === "/sync/v1/push" && request.method === "POST") {
        const contentLength = Number(request.headers.get("content-length") || 0);
        if (Number.isFinite(contentLength) && contentLength > 5 * 1024 * 1024) {
          return jsonResponse({ error: "too_large" }, 413);
        }
        const raw = await request.text();
        if (new TextEncoder().encode(raw).byteLength > 5 * 1024 * 1024) {
          return jsonResponse({ error: "too_large" }, 413);
        }
        return stub.fetch(
          new Request("https://do.internal/push", {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: raw,
          }),
        );
      }

      if (url.pathname === "/sync/v1/events" && request.method === "GET") {
        const sinceSeq = queryIntParam(url, "since_seq", 0, 0, Number.MAX_SAFE_INTEGER);
        const timeoutMs = queryIntParam(url, "timeout_ms", 20000, 500, 25000);
        if (sinceSeq === null || timeoutMs === null) return jsonResponse({ error: "bad_cursor" }, 400);
        const target = new URL("https://do.internal/events");
        target.searchParams.set("since_seq", String(sinceSeq));
        target.searchParams.set("timeout_ms", String(timeoutMs));
        return stub.fetch(new Request(target.toString(), { method: "GET" }));
      }

      if (url.pathname === "/sync/v1" && request.method === "DELETE") {
        // 先重置 DO（成功后再删 D1 密钥包），避免 DO 失败时密钥包已毁但密文仍在。
        const resetResp = await stub.fetch(new Request("https://do.internal/reset", { method: "POST" }));
        if (!resetResp.ok) {
          return resetResp;
        }
        await env.DB.prepare("DELETE FROM user_keys WHERE user_id = ?").bind(ctx.userId).run();
        return resetResp;
      }

      if (url.pathname === "/sync/v1/keys" && request.method === "GET") {
        const row = await env.DB.prepare("SELECT salt, wrapped_dek FROM user_keys WHERE user_id = ?")
          .bind(ctx.userId)
          .first<{ salt: string; wrapped_dek: string }>();
        return jsonResponse({ key: row ? { salt: row.salt, wrapped_dek: row.wrapped_dek } : null });
      }

      if (url.pathname === "/sync/v1/keys" && request.method === "PUT") {
        const rawBody = (await request.json().catch(() => ({}))) as { salt?: string; wrapped_dek?: string } | null;
        const body = rawBody && typeof rawBody === "object" ? rawBody : {};
        const salt = typeof body.salt === "string" ? body.salt.trim() : "";
        const wrapped = typeof body.wrapped_dek === "string" ? body.wrapped_dek.trim() : "";
        if (!/^[A-Za-z0-9+/=_-]{20,40}$/.test(salt) || !/^[A-Za-z0-9+/=_-]{40,200}$/.test(wrapped)) {
          return jsonResponse({ error: "bad_key_envelope", message: "密钥包格式不正确" }, 400);
        }
        // 密钥包一旦创建不允许被已登录会话绕过原口令直接覆盖；需要换口令时须先显式删除云端同步数据。
        const res = await env.DB.prepare("INSERT OR IGNORE INTO user_keys (user_id, salt, wrapped_dek, updated_at) VALUES (?, ?, ?, ?)")
          .bind(ctx.userId, salt, wrapped, Date.now())
          .run();
        if (Number(res.meta?.changes ?? 0) !== 1) {
          return jsonResponse({ error: "key_exists", message: "云端已有密钥同步口令包" }, 409);
        }
        return jsonResponse({ ok: true });
      }
    }

    return jsonResponse({ error: "not_found" }, 404);
  },
};
