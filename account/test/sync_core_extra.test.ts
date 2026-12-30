import { test } from "node:test";
import assert from "node:assert/strict";
import {
  KEY_PATTERN,
  MAX_ITEM_VALUE_BYTES,
  MAX_PUSH_BYTES,
  MAX_PUSH_ITEMS,
  planPush,
  rowToWire,
  validatePushInputs,
  type StoredRow,
} from "../src/sync_core.ts";

test("KEY_PATTERN 与 key 边界：首字符字母数字、长度 1..200、允许字符集", () => {
  assert.ok(KEY_PATTERN.test("a"));
  assert.ok(KEY_PATTERN.test("A1_.:#@-"));
  assert.ok(KEY_PATTERN.test("k" + "x".repeat(199)));
  assert.ok(!KEY_PATTERN.test("k" + "x".repeat(200)), "201 字符必须拒绝");
  for (const bad of ["", ".lead", "_lead", "-lead", ":lead", "has space", "a/b", "a\nb", "键", "a\u0000"]) {
    assert.ok(!KEY_PATTERN.test(bad), `不应接受 key: ${JSON.stringify(bad)}`);
    assert.equal(validatePushInputs([{ key: bad, base_rev: 0, value: 1 }]), "invalid item key");
  }
});

test("validatePushInputs：数组类型/数量、base_rev、deleted 与 value 组合", () => {
  for (const bad of [null, undefined, {}, "x", 42, []]) {
    assert.ok(validatePushInputs(bad));
  }
  assert.ok(validatePushInputs(Array.from({ length: MAX_PUSH_ITEMS + 1 }, (_, i) => ({ key: `k${i}`, base_rev: 0, value: 1 }))));
  assert.equal(validatePushInputs(Array.from({ length: MAX_PUSH_ITEMS }, (_, i) => ({ key: `k${i}`, base_rev: 0, value: i }))), null);

  assert.equal(validatePushInputs([null]), "invalid item key");
  assert.equal(validatePushInputs([{ key: 123, base_rev: 0, value: 1 }]), "invalid item key");
  for (const br of [-1, 1.5, NaN, Infinity, Number.MAX_SAFE_INTEGER + 1, "0", null]) {
    assert.equal(validatePushInputs([{ key: "ok", base_rev: br, value: 1 }]), "invalid base_rev", `base_rev=${String(br)}`);
  }
  assert.equal(validatePushInputs([{ key: "ok", base_rev: 0, value: 1, deleted: "false" }]), "invalid deleted flag");
  assert.equal(validatePushInputs([{ key: "ok", base_rev: 0, value: null }]), "non-deleted item requires value");
  assert.equal(validatePushInputs([{ key: "ok", base_rev: 0, deleted: true, value: 0 }]), "tombstone item must not carry value");
  assert.equal(validatePushInputs([{ key: "ok", base_rev: 0, deleted: false }]), "non-deleted item requires value");
  assert.equal(validatePushInputs([{ key: "ok", base_rev: 0, deleted: true }]), null);
  assert.equal(validatePushInputs([{ key: "ok", base_rev: 0, deleted: true, value: null }]), null);
  assert.equal(validatePushInputs([{ key: "ok", base_rev: 0, deleted: false, value: false }]), null);
  assert.equal(validatePushInputs([{ key: "ok", base_rev: 0, value: 0 }]), null, "falsy 非 null 值（0/false）应合法");
});

test("validatePushInputs：单值 256 KiB 与批次 4 MiB 的字节边界", () => {
  const exact = "a".repeat(MAX_ITEM_VALUE_BYTES - 2); // JSON 字符串含首尾两个引号
  assert.equal(validatePushInputs([{ key: "sz", base_rev: 0, value: exact }]), null);
  const tooBig = "a".repeat(MAX_ITEM_VALUE_BYTES - 1);
  assert.equal(validatePushInputs([{ key: "sz", base_rev: 0, value: tooBig }]), "item value too large");

  // 多字节 UTF-8 按字节而非字符计长
  const utf8Big = "界".repeat(Math.ceil((MAX_ITEM_VALUE_BYTES + 1) / 3));
  assert.equal(validatePushInputs([{ key: "sz", base_rev: 0, value: utf8Big }]), "item value too large");

  // 批次总字节：用多个未超单值上限的小值累加到 4 MiB 以上
  const chunk = "b".repeat(200 * 1024);
  const batch = Array.from({ length: 21 }, (_, i) => ({ key: `batch.${i}`, base_rev: 0, value: chunk }));
  assert.ok(validatePushInputs(batch), "21 × 200KiB > 4MiB 批次必须拒绝");
  const fitBatch = Array.from({ length: 20 }, (_, i) => ({ key: `batch.${i}`, base_rev: 0, value: "b".repeat(200 * 1024 - 2048) }));
  const total = fitBatch.reduce((acc, it) => acc + new TextEncoder().encode(JSON.stringify(it)).length, 0);
  assert.ok(total <= MAX_PUSH_BYTES, `构造批次应 <= 4MiB，实际 ${total}`);
  assert.equal(validatePushInputs(fitBatch), null);
});

test("planPush：冲突不消耗 seq、墓碑写入与部分成功、Map 原地更新", () => {
  const existing = new Map<string, StoredRow>();
  existing.set("a", { key: "a", rev: 5, deleted: 0, value: JSON.stringify({ v: "old" }) });
  const res = planPush(
    existing,
    [
      { key: "a", base_rev: 1, value: "wrong" },
      { key: "b", base_rev: 0, value: [1, 2] },
      { key: "a", base_rev: 5, deleted: true },
    ],
    10,
  );
  assert.equal(res.nextSeq, 11, "只有实际应用的一条写入推进 seq");
  assert.deepEqual(res.applied, [{ key: "b", rev: 11 }]);
  assert.equal(res.conflicts.length, 1);
  assert.deepEqual(res.conflicts[0], { key: "a", rev: 5, deleted: false, value: { v: "old" } });
  assert.equal(existing.get("a")?.value, '{"v":"old"}', "冲突与未应用条目不得覆盖原值");
  assert.equal(existing.get("b")?.value, "[1,2]");

  const allConflict = planPush(existing, [{ key: "missing", base_rev: 3, value: 1 }], res.nextSeq);
  assert.equal(allConflict.nextSeq, res.nextSeq);
  assert.deepEqual(allConflict.conflicts[0], { key: "missing", rev: 0, deleted: true, value: null });

  const del = planPush(existing, [{ key: "a", base_rev: 5, deleted: true }], allConflict.nextSeq);
  assert.equal(del.rows[0].deleted, 1);
  assert.equal(del.rows[0].value, null);
  assert.deepEqual(rowToWire(del.rows[0]), { key: "a", rev: del.rows[0].rev, deleted: true, value: null });
});

test("rowToWire：deleted 仅识别 1，非墓碑 null 值与 JSON 值正确映射", () => {
  assert.deepEqual(rowToWire({ key: "x", rev: 1, deleted: 1, value: "123" }), { key: "x", rev: 1, deleted: true, value: null });
  assert.deepEqual(rowToWire({ key: "x", rev: 1, deleted: 2, value: "123" }), { key: "x", rev: 1, deleted: false, value: 123 });
  assert.deepEqual(rowToWire({ key: "x", rev: 1, deleted: 0, value: null }), { key: "x", rev: 1, deleted: false, value: null });
  assert.deepEqual(rowToWire({ key: "x", rev: 1, deleted: 0, value: "null" }), { key: "x", rev: 1, deleted: false, value: null });
});
