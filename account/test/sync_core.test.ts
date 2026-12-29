import { test } from "node:test";
import assert from "node:assert/strict";
import { planPush, validatePushInputs, rowToWire, type StoredRow } from "../src/sync_core.ts";

test("同步仲裁：base_rev 相符写入并分配单调 rev，不符返回冲突且不覆盖", () => {
  const map = new Map<string, StoredRow>();
  const r1 = planPush(map, [{ key: "defaults.model", base_rev: 0, value: { model: "a" } }], 0);
  assert.equal(r1.applied.length, 1);
  assert.equal(r1.nextSeq, 1);
  assert.equal(r1.conflicts.length, 0);

  // 并发拿着 base_rev=0 写同一条目：被拒并带回当前服务端值
  const r2 = planPush(map, [{ key: "defaults.model", base_rev: 0, value: { model: "b" } }], r1.nextSeq);
  assert.equal(r2.applied.length, 0);
  assert.equal(r2.conflicts.length, 1);
  assert.equal(r2.conflicts[0].value && (r2.conflicts[0].value as { model: string }).model, "a");

  // 不同条目不受同批其他条目 base_rev 冲突影响
  const r3 = planPush(
    map,
    [
      { key: "defaults.model", base_rev: 0, value: { model: "b" } },
      { key: "privacy", base_rev: 0, value: { enabled: true } },
    ],
    r2.nextSeq,
  );
  assert.equal(r3.applied.length, 1);
  assert.equal(r3.conflicts.length, 1);

  // 墓碑删除后不带值
  const del = planPush(map, [{ key: "privacy", base_rev: r3.applied[0].rev, deleted: true }], r3.nextSeq);
  assert.equal(del.rows.length, 1);
  assert.equal(rowToWire(del.rows[0]).deleted, true);
});

test("输入限额与重复 key 去重", () => {
  assert.ok(validatePushInputs([]));
  assert.ok(validatePushInputs([{ key: "bad key with space", base_rev: 0, value: 1 }]));
  assert.ok(validatePushInputs([{ key: "ok", base_rev: 0 }]));
  assert.ok(validatePushInputs([{ key: "ok", base_rev: 0, deleted: true, value: 1 }]));
  assert.equal(validatePushInputs([{ key: "secret:cred:deepseek", base_rev: 0, value: { enc: "x" } }]), null);

  const map = new Map<string, StoredRow>();
  const res = planPush(map, [
    { key: "same", base_rev: 0, value: 1 },
    { key: "same", base_rev: 0, value: 2 },
  ], 0);
  assert.equal(res.applied.length, 1);
  assert.equal(res.rows[0].value, "1");
  assert.ok(validatePushInputs([
    { key: "same", base_rev: 0, value: 1 },
    { key: "same", base_rev: 0, value: 2 },
  ]), "入参校验必须拒绝同批重复 key");
  assert.equal(validatePushInputs([{ key: "deepseek@header:x-key", base_rev: 0, value: 1 }]), null);
  assert.equal(validatePushInputs([{ key: "deepseek#key1", base_rev: 0, value: 1 }]), null);
  assert.equal(validatePushInputs([{ key: "中文键", base_rev: 0, value: 1 }]), "invalid item key");
  const bigUtf8 = "汉".repeat(140 * 1024);
  assert.ok(
    validatePushInputs([
      { key: "a", base_rev: 0, value: bigUtf8 },
      { key: "b", base_rev: 0, value: bigUtf8 },
      { key: "c", base_rev: 0, value: bigUtf8 },
    ]),
    "UTF-8 字节数超 4 MiB 的批次必须拒绝",
  );
});
