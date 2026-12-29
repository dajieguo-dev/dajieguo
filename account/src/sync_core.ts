// 每用户同步条目的纯仲裁逻辑：base_rev 乐观并发检查 + 单调全局 seq（同时充当条目 rev）+ 墓碑。
// 合并策略在客户端 Rust 完成，服务端只存与仲裁，未来客户端做 E2EE 密文同步时本层无需改动。

export interface WireItem {
  key: string;
  rev: number;
  deleted: boolean;
  value: unknown | null;
}

export interface StoredRow {
  key: string;
  rev: number;
  deleted: number;
  value: string | null;
}

export interface PushInput {
  key: string;
  base_rev: number;
  deleted?: boolean;
  value?: unknown;
}

export interface PushPlanResult {
  nextSeq: number;
  applied: Array<{ key: string; rev: number }>;
  conflicts: WireItem[];
  rows: StoredRow[];
}

export const MAX_PUSH_ITEMS = 200;
export const MAX_ITEM_VALUE_BYTES = 256 * 1024;
export const MAX_PUSH_BYTES = 4 * 1024 * 1024;
export const KEY_PATTERN = /^[A-Za-z0-9][A-Za-z0-9_.:#@-]{0,199}$/;

export function rowToWire(row: StoredRow): WireItem {
  return {
    key: row.key,
    rev: row.rev,
    deleted: row.deleted === 1,
    value: row.deleted === 1 || row.value === null ? null : JSON.parse(row.value),
  };
}

export function validatePushInputs(items: unknown): string | null {
  if (!Array.isArray(items) || items.length === 0 || items.length > MAX_PUSH_ITEMS) {
    return `items must contain 1..${MAX_PUSH_ITEMS} entries`;
  }
  const seen = new Set<string>();
  let totalBytes = 0;
  for (const raw of items as PushInput[]) {
    if (!raw || typeof raw !== "object" || typeof raw.key !== "string" || !KEY_PATTERN.test(raw.key)) {
      return "invalid item key";
    }
    if (seen.has(raw.key)) {
      return "duplicate item key in batch";
    }
    seen.add(raw.key);
    if (typeof raw.base_rev !== "number" || !Number.isSafeInteger(raw.base_rev) || raw.base_rev < 0) {
      return "invalid base_rev";
    }
    if (typeof raw.deleted !== "undefined" && typeof raw.deleted !== "boolean") {
      return "invalid deleted flag";
    }
    if (!raw.deleted && (raw.value === undefined || raw.value === null)) {
      return "non-deleted item requires value";
    }
    if (raw.deleted && raw.value !== undefined && raw.value !== null) {
      return "tombstone item must not carry value";
    }
    const itemBytes = new TextEncoder().encode(JSON.stringify(raw)).length;
    totalBytes += itemBytes;
    if (!raw.deleted) {
      const size = new TextEncoder().encode(JSON.stringify(raw.value)).length;
      if (size > MAX_ITEM_VALUE_BYTES) {
        return "item value too large";
      }
    }
  }
  if (totalBytes > MAX_PUSH_BYTES) {
    return "push batch too large";
  }
  return null;
}

/** 调用方需在同步（无 await 穿插）段或 transactionSync 内执行，保证并发 push 串行原子。 */
export function planPush(existing: Map<string, StoredRow>, items: PushInput[], startSeq: number): PushPlanResult {
  let seq = startSeq;
  const applied: Array<{ key: string; rev: number }> = [];
  const conflicts: WireItem[] = [];
  const rows: StoredRow[] = [];
  const seenInBatch = new Map<string, PushInput>();
  // 同一批里重复出现同一个 key 时只处理第一条，避免用旧 base_rev 撞自己刚写的新 rev
  for (const item of items) {
    if (!seenInBatch.has(item.key)) seenInBatch.set(item.key, item);
  }
  for (const [key, input] of seenInBatch) {
    const cur = existing.get(key);
    const curRev = cur ? cur.rev : 0;
    if (curRev !== input.base_rev) {
      conflicts.push(cur ? rowToWire(cur) : { key, rev: 0, deleted: true, value: null });
      continue;
    }
    seq += 1;
    const deleted = input.deleted ? 1 : 0;
    const row: StoredRow = {
      key,
      rev: seq,
      deleted,
      value: deleted ? null : JSON.stringify(input.value),
    };
    existing.set(key, row);
    rows.push(row);
    applied.push({ key, rev: seq });
  }
  return { nextSeq: seq, applied, conflicts, rows };
}
