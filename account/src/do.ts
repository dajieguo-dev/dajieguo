// 每用户一个 Durable Object（SQLite 存储）：全局单调 seq、base_rev 乐观并发仲裁、分页拉取、代际重置与实时长轮询。

import { planPush, rowToWire, validatePushInputs, type PushInput, type StoredRow } from "./sync_core.ts";

interface Waiter {
  since: number;
  timer: ReturnType<typeof setTimeout>;
  resolve: (seq: number) => void;
}

function nonNegInt(v: unknown, fallback: number): number {
  const n = typeof v === "number" ? v : Number(v);
  return Number.isSafeInteger(n) && n >= 0 ? n : fallback;
}

export class UserSync {
  private ctx: DurableObjectState;
  private waiters = new Set<Waiter>();

  constructor(ctx: DurableObjectState, _env: unknown) {
    this.ctx = ctx;
    this.ctx.storage.sql.exec(`
      CREATE TABLE IF NOT EXISTS sync_items (
        key TEXT PRIMARY KEY,
        rev INTEGER NOT NULL,
        deleted INTEGER NOT NULL DEFAULT 0,
        value TEXT,
        updated_at INTEGER NOT NULL,
        device_id TEXT NOT NULL DEFAULT ''
      );
      CREATE INDEX IF NOT EXISTS idx_sync_items_rev ON sync_items(rev);
      CREATE TABLE IF NOT EXISTS sync_meta (
        k TEXT PRIMARY KEY,
        v TEXT NOT NULL
      );
    `);
    this.ctx.storage.sql.exec("INSERT OR IGNORE INTO sync_meta (k, v) VALUES ('next_seq', '0')");
    this.ctx.storage.sql.exec("INSERT OR IGNORE INTO sync_meta (k, v) VALUES ('epoch', '1')");
    this.ctx.storage.sql.exec("INSERT OR IGNORE INTO sync_meta (k, v) VALUES ('reset_seq', '0')");
  }

  private getMetaNum(k: string): number {
    const rows = this.ctx.storage.sql.exec("SELECT v FROM sync_meta WHERE k = ?", k).toArray();
    return rows.length ? nonNegInt(rows[0].v, 0) : 0;
  }

  private setMetaNum(k: string, v: number): void {
    this.ctx.storage.sql.exec("UPDATE sync_meta SET v = ? WHERE k = ?", String(v), k);
  }

  private getSeq(): number {
    return this.getMetaNum("next_seq");
  }

  async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    const rawBody: unknown = request.method === "GET" ? {} : await request.json().catch(() => ({}));
    const body = (rawBody && typeof rawBody === "object" && !Array.isArray(rawBody) ? rawBody : {}) as Record<string, unknown>;

    if (url.pathname === "/pull" && request.method === "POST") {
      const rawCursor = Number(body.cursor ?? 0);
      const rawLimit = Number(body.limit ?? 500);
      if (!Number.isSafeInteger(rawCursor) || rawCursor < 0 || !Number.isSafeInteger(rawLimit)) {
        return Response.json({ error: "bad_cursor" }, { status: 400 });
      }
      const cursor = rawCursor;
      const limit = Math.min(500, Math.max(1, rawLimit));
      const rows = this.ctx.storage.sql
        .exec("SELECT key, rev, deleted, value FROM sync_items WHERE rev > ? ORDER BY rev ASC LIMIT ?", cursor, limit + 1)
        .toArray() as unknown as StoredRow[];
      const hasMore = rows.length > limit;
      const page = hasMore ? rows.slice(0, limit) : rows;
      const nextCursor = page.length ? page[page.length - 1].rev : cursor;
      return Response.json({
        items: page.map(rowToWire),
        next_cursor: nextCursor,
        has_more: hasMore,
        epoch: this.getMetaNum("epoch"),
        reset_seq: this.getMetaNum("reset_seq"),
        head_seq: this.getSeq(),
      });
    }

    if (url.pathname === "/push" && request.method === "POST") {
      const items = (Array.isArray(body.items) ? body.items : []) as PushInput[];
      const invalid = validatePushInputs(items);
      if (invalid) {
        return Response.json({ error: "bad_items", message: invalid }, { status: 400 });
      }
      const deviceId = typeof body.device_id === "string" ? body.device_id.slice(0, 80) : "";
      const result = this.ctx.storage.transactionSync(() => {
        const map = new Map<string, StoredRow>();
        for (const item of items) {
          if (map.has(item.key)) continue;
          const found = this.ctx.storage.sql
            .exec("SELECT key, rev, deleted, value FROM sync_items WHERE key = ?", item.key)
            .toArray();
          if (found.length) map.set(item.key, found[0] as unknown as StoredRow);
        }
        const plan = planPush(map, items, this.getSeq());
        for (const row of plan.rows) {
          this.ctx.storage.sql.exec(
            `INSERT INTO sync_items (key, rev, deleted, value, updated_at, device_id)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT(key) DO UPDATE SET rev = excluded.rev, deleted = excluded.deleted,
               value = excluded.value, updated_at = excluded.updated_at, device_id = excluded.device_id`,
            row.key,
            row.rev,
            row.deleted,
            row.value,
            Date.now(),
            deviceId,
          );
        }
        this.setMetaNum("next_seq", plan.nextSeq);
        return plan;
      });
      if (result.applied.length > 0) this.notifyWaiters(result.nextSeq);
      return Response.json({ applied: result.applied, conflicts: result.conflicts, max_seq: result.nextSeq });
    }

    if (url.pathname === "/events" && request.method === "GET") {
      const since = nonNegInt(url.searchParams.get("since_seq"), 0);
      const timeoutMs = Math.min(25000, Math.max(500, nonNegInt(url.searchParams.get("timeout_ms"), 20000)));
      const cur = this.getSeq();
      if (cur > since) return Response.json({ seq: cur, epoch: this.getMetaNum("epoch") });
      const seq = await new Promise<number>((resolve) => {
        const cleanup = () => {
          clearTimeout(waiter.timer);
          this.waiters.delete(waiter);
        };
        const waiter: Waiter = {
          since,
          timer: setTimeout(() => {
            cleanup();
            resolve(this.getSeq());
          }, timeoutMs),
          resolve,
        };
        const onAbort = () => {
          cleanup();
          resolve(this.getSeq());
        };
        request.signal.addEventListener("abort", onAbort, { once: true });
        this.waiters.add(waiter);
      });
      return Response.json({ seq, epoch: this.getMetaNum("epoch") });
    }

    if (url.pathname === "/reset" && request.method === "POST") {
      // 清空条目同时推进 next_seq 与代际 epoch，并记录 reset_seq：旧设备据此识别云端已被清空，不会把旧基准误判成本地改动重传或误删本地。
      const reset = this.ctx.storage.transactionSync(() => {
        const nextSeq = this.getSeq() + 1;
        const nextEpoch = this.getMetaNum("epoch") + 1;
        this.setMetaNum("next_seq", nextSeq);
        this.setMetaNum("epoch", nextEpoch);
        this.setMetaNum("reset_seq", nextSeq);
        this.ctx.storage.sql.exec("DELETE FROM sync_items");
        return { seq: nextSeq, epoch: nextEpoch };
      });
      this.notifyWaiters(reset.seq);
      return Response.json({ ok: true, seq: reset.seq, epoch: reset.epoch });
    }

    return Response.json({ error: "not_found" }, { status: 404 });
  }

  private notifyWaiters(latestSeq: number): void {
    for (const w of Array.from(this.waiters)) {
      if (latestSeq > w.since) {
        clearTimeout(w.timer);
        this.waiters.delete(w);
        w.resolve(latestSeq);
      }
    }
  }
}
