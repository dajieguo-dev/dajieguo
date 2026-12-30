// 测试辅助：用 node:sqlite 内存库模拟 D1 的 prepare/bind/first/run/all/batch 接口，跑真实迁移 SQL。

import { DatabaseSync } from "node:sqlite";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

export function applySchema(db: DatabaseSync): void {
  const sqlPath = fileURLToPath(new URL("../../migrations/0001_init.sql", import.meta.url));
  db.exec(readFileSync(sqlPath, "utf8"));
}

type SqlParam = string | number | bigint | null;

function normalizeParams(params: unknown[]): SqlParam[] {
  return params.map((p) => {
    if (p === undefined || p === null) return null;
    if (typeof p === "boolean") return p ? 1 : 0;
    return p as SqlParam;
  });
}

export class MockD1Statement {
  readonly db: DatabaseSync;
  readonly sql: string;
  params: SqlParam[];

  constructor(db: DatabaseSync, sql: string, params: SqlParam[] = []) {
    this.db = db;
    this.sql = sql;
    this.params = params;
  }

  bind(...args: unknown[]): MockD1Statement {
    return new MockD1Statement(this.db, this.sql, normalizeParams(args));
  }

  async first<T = Record<string, unknown>>(): Promise<T | null> {
    const row = this.db.prepare(this.sql).get(...this.params);
    return (row ? { ...row } : null) as T | null;
  }

  async run(): Promise<{ meta: { changes: number }; success: boolean }> {
    const res = this.db.prepare(this.sql).run(...this.params);
    return { meta: { changes: Number(res.changes) }, success: true };
  }

  async all<T = Record<string, unknown>>(): Promise<{ results: T[]; success: boolean }> {
    const rows = this.db.prepare(this.sql).all(...this.params);
    return { results: rows.map((r) => ({ ...r })) as T[], success: true };
  }

  runSyncInBatch(): void {
    this.db.prepare(this.sql).run(...this.params);
  }
}

export class MockD1 {
  readonly raw: DatabaseSync;
  batchCalls = 0;

  constructor(raw?: DatabaseSync) {
    this.raw = raw ?? new DatabaseSync(":memory:");
    applySchema(this.raw);
  }

  prepare(sql: string): MockD1Statement {
    return new MockD1Statement(this.raw, sql);
  }

  async batch(statements: MockD1Statement[]): Promise<unknown[]> {
    this.batchCalls++;
    this.raw.exec("BEGIN");
    try {
      for (const s of statements) s.runSyncInBatch();
      this.raw.exec("COMMIT");
    } catch (err) {
      this.raw.exec("ROLLBACK");
      throw err;
    }
    return statements.map(() => ({ success: true }));
  }

  queryAll(sql: string, ...params: unknown[]): Array<Record<string, unknown>> {
    return this.raw.prepare(sql).all(...normalizeParams(params)).map((r) => ({ ...r }));
  }

  exec(sql: string, ...params: unknown[]): void {
    if (params.length) this.raw.prepare(sql).run(...normalizeParams(params));
    else this.raw.exec(sql);
  }

  close(): void {
    this.raw.close();
  }
}
