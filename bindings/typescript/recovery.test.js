import test from "node:test";
import assert from "node:assert/strict";
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import {
  Client,
  DisconnectedError,
  DjgError,
  RunNotFoundError,
  TimeoutError,
} from "./index.js";

const HERE = fileURLToPath(new URL(".", import.meta.url));
const FIXTURES = join(HERE, "..", "fixtures");
const CONTRACT_PATH = join(FIXTURES, "sdk_event_recovery_cases.json");

function fakeLauncher() {
  const dir = mkdtempSync(join(tmpdir(), "djg-ts-contract-"));
  const scriptSrc = join(FIXTURES, "fake_stdio_server.py");
  const py = process.env.PYTHON || "python3";
  let launcher;
  if (process.platform === "win32") {
    const script = join(dir, "fake_stdio_server.py");
    writeFileSync(script, readFileSync(scriptSrc));
    launcher = join(dir, "fake-djg.cmd");
    writeFileSync(launcher, `@echo off\r\n"${py}" "${script}" %*\r\n`, "utf8");
  } else {
    launcher = join(dir, "fake-djg");
    writeFileSync(launcher, `#!/bin/sh\nexec "${py}" "${scriptSrc}" "$@"\n`, "utf8");
    chmodSync(launcher, 0o755);
  }
  return { dir, launcher };
}

function isGap(ev) {
  return ev.event === "event_gap" || ev.category === "gap";
}

async function withTimeout(promise, ms, label = "operation") {
  let timer;
  try {
    return await Promise.race([
      promise,
      new Promise((_, reject) => {
        timer = setTimeout(() => reject(new Error(`${label} timed out after ${ms}ms`)), ms);
      }),
    ]);
  } finally {
    clearTimeout(timer);
  }
}

function assertSeqs(events, want) {
  assert.deepEqual(events.map((ev) => String(ev.seq)), want);
}

test("TS handshake phases, stderr flood drain and real handshake stress", { timeout: 120_000 }, async (t) => {
  await t.test("initialize timeout has phase/waited/exited/stderr tail", async () => {
    const { dir, launcher } = fakeLauncher();
    try {
      const t0 = Date.now();
      await assert.rejects(
        Client.connect({
          workspace: dir, executable: launcher, timeoutMs: 5000, initializeTimeoutMs: 1000,
          env: { FAKE_MODE: "init_hang" },
        }),
        (err) => {
          assert.ok(err instanceof TimeoutError, `expected TimeoutError, got ${err}`);
          assert.equal(err.phase, "initialize");
          assert.equal(err.childExited, false);
          assert.ok(err.stderrTail.includes("marker-123"), err.stderrTail);
          assert.match(err.message, /phase=initialize/);
          assert.match(err.message, /child_exited=false/);
          assert.equal(err.budgetMs, 1000);
          return true;
        },
      );
      assert.ok(Date.now() - t0 < 8000);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  await t.test("precise initialize budget on fixed 0.8s slow init", async () => {
    const { dir, launcher } = fakeLauncher();
    try {
      await assert.rejects(
        Client.connect({
          workspace: dir, executable: launcher, timeoutMs: 3000, initializeTimeoutMs: 250,
          env: { FAKE_MODE: "slow_init_ok" },
        }),
        (err) => err instanceof TimeoutError && err.phase === "initialize" && err.budgetMs === 250,
      );
      const c = await Client.connect({
        workspace: dir, executable: launcher, timeoutMs: 300, initializeTimeoutMs: 5000,
        env: { FAKE_MODE: "slow_init_ok" },
      });
      assert.equal(await c.ping({ timeoutMs: 1000 }), true);
      await c.close();
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  await t.test("normal request timeout phase=request and legacy timeout budget", async () => {
    const { dir, launcher } = fakeLauncher();
    try {
      const client = await Client.connect({
        workspace: dir, executable: launcher, timeoutMs: 2000, env: { FAKE_MODE: "unresponsive" },
      });
      try {
        await assert.rejects(client.ping({ timeoutMs: 120 }), (err) => {
          assert.ok(err instanceof TimeoutError);
          assert.equal(err.phase, "request");
          assert.match(err.message, /method=ping/);
          return true;
        });
      } finally {
        await client.close();
      }
      // 普通请求 timeoutMs=200ms 不会压缩 initialize 独立预算：slow_init_ok 0.8s 慢握手仍成功。
      const ok = await Client.connect({
        workspace: dir, executable: launcher, timeoutMs: 200, initializeTimeoutMs: 5000,
        env: { FAKE_MODE: "slow_init_ok" },
      });
      await ok.close();
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  await t.test("child exit during initialize fails fast with stderr tail", async () => {
    const { dir, launcher } = fakeLauncher();
    try {
      const t0 = Date.now();
      await assert.rejects(
        Client.connect({
          workspace: dir, executable: launcher, timeoutMs: 3000, env: { FAKE_MODE: "init_exit" },
        }),
        (err) => err instanceof DjgError && err.message.includes("marker-456"),
      );
      assert.ok(Date.now() - t0 < 8000);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  await t.test("2 MiB stderr flood per child never blocks initialize (16 handshakes)", async () => {
    for (let round = 0; round < 4; round++) {
      const clients = await Promise.all(Array.from({ length: 4 }, async () => {
        const { dir, launcher } = fakeLauncher();
        const client = await Client.connect({
          workspace: dir, executable: launcher, initializeTimeoutMs: 15_000,
          env: { FAKE_MODE: "stderr_flood" },
        });
        return { client, dir };
      }));
      try {
        assert.ok((await Promise.all(clients.map(({ client }) => client.ping()))).every(Boolean));
      } finally {
        await Promise.all(clients.map(async ({ client, dir }) => {
          await client.close();
          rmSync(dir, { recursive: true, force: true });
        }));
      }
    }
  });

  const bin = process.env.DJG_BIN;
  if (bin) {
    await t.test("real djg 30 sequential + 24 concurrent handshakes", async () => {
      const { dir } = fakeLauncher();
      const home = join(dir, "home");
      try {
        for (let i = 0; i < 30; i++) {
          const c = await Client.connect({
            workspace: dir, executable: bin, timeoutMs: 5000, initializeTimeoutMs: 25_000,
            env: { DAJIEGUO_HOME: home },
          });
          assert.equal(await c.ping(), true);
          await c.close();
        }
        const clients = await Promise.all(Array.from({ length: 24 }, () => Client.connect({
          workspace: dir, executable: bin, timeoutMs: 5000, initializeTimeoutMs: 25_000,
          env: { DAJIEGUO_HOME: home },
        })));
        assert.ok((await Promise.all(clients.map((c) => c.ping()))).every(Boolean));
        await Promise.all(clients.map((c) => c.close()));
      } finally {
        rmSync(dir, { recursive: true, force: true });
      }
    });
  }
});

test("TS shared recovery contract: gap report, dedup, backfill, cancel, disconnect terminal", { timeout: 60_000 }, async () => {
  const f = JSON.parse(readFileSync(CONTRACT_PATH, "utf8"));
  const sid = f.session_id;
  const openClient = async (mode = "contract", extra = {}) => {
    const fl = fakeLauncher();
    const client = await Client.connect({
      workspace: fl.dir, executable: fl.launcher, timeoutMs: 5000,
      env: { FAKE_MODE: mode, FAKE_CONTRACT_FIXTURE: CONTRACT_PATH, ...extra },
    });
    return { client, cleanupDir: fl.dir, launcherDir: fl.dir };
  };

  const main = await openClient();
  try {
    const sub = await main.client.subscribeEvents({ sessionId: sid });
    const got = [];
    for (let i = 0; i < 5; i++) got.push(await withTimeout(sub.next().then((r) => r.value), 5000, "sub.next"));
    const committed = got.filter((ev) => !isGap(ev));
    const gaps = got.filter(isGap);
    assertSeqs(committed, f.expected_live.committed_seqs);
    assert.equal(committed[0].text, f.expected_live.first_text);
    assert.equal(gaps.length, f.expected_live.gaps.length);
    gaps.forEach((g, i) => {
      assert.equal(g.from_seq, f.expected_live.gaps[i].from_seq);
      assert.equal(g.to_seq, f.expected_live.gaps[i].to_seq);
      assert.equal(g.reason, f.expected_live.gaps[i].reason);
      assert.ok(g.after_seq != null);
    });

    assert.equal(await main.client.cancelRun(f.cancel_target), f.cancel_result);
    const he = f.history_expect;
    const page = await main.client.readEventsPage(sid, { afterSeq: "0", limit: he.page_limit });
    assertSeqs(page.events, he.first_page_seqs);
    assert.equal(page.next_after_seq, he.first_next_after_seq);
    const page2 = await main.client.readEventsPage(sid, { cursor: page.next_after_seq, limit: he.page_limit });
    assert.equal(page2.events[0].seq, "4");
    assertSeqs(await main.client.readEvents(sid, { afterSeq: "0", limit: he.page_limit }), he.all_seqs);
    assertSeqs(await main.client.readEvents(sid, { afterSeq: he.after_seq, limit: 2 }), he.after_seqs);
    assertSeqs(await main.client.readEvents(sid, { runId: "run-b", limit: 2 }), he.run_b_seqs);
    assertSeqs(await main.client.readEvents(sid, { limit: he.page_limit, maxPages: 1 }), he.first_page_seqs);
    await sub.close();
  } finally {
    await main.client.close();
    rmSync(main.cleanupDir, { recursive: true, force: true });
    rmSync(main.launcherDir, { recursive: true, force: true });
  }

  const dying = await openClient("contract", { FAKE_EXIT_AFTER_LIVE: "1" });
  try {
    const sub = await dying.client.subscribeEvents(sid);
    let count = 0;
    await assert.rejects(
      (async () => { for await (const _ev of sub) count++; })(),
      DisconnectedError,
    );
    assert.ok(count >= 3);
  } finally {
    await dying.client.close();
    rmSync(dying.cleanupDir, { recursive: true, force: true });
    rmSync(dying.launcherDir, { recursive: true, force: true });
  }

  const after = await openClient("contract");
  try {
    for (const term of Object.values(f.terminals)) {
      const got = await after.client.getTerminal(term.run_id, { sessionId: sid });
      if (term.status === "running") assert.equal(got, null);
      else {
        assert.equal(got.status, term.status);
        assert.equal(got.text, term.text);
      }
    }
    await assert.rejects(after.client.getTerminal("missing-run", { sessionId: sid }), RunNotFoundError);
  } finally {
    await after.client.close();
    rmSync(after.cleanupDir, { recursive: true, force: true });
    rmSync(after.launcherDir, { recursive: true, force: true });
  }
});

test("TS burst overflow emits explicit gaps and never silently skips (514 regression)", { timeout: 60_000 }, async () => {
  const f = JSON.parse(readFileSync(CONTRACT_PATH, "utf8"));
  const count = f.burst.count;
  for (const maxBuffer of [undefined, f.burst.max_buffer]) {
    const subDir = mkdtempSync(join(tmpdir(), "djg-ts-burst-"));
    const launch = fakeLauncher();
    const client = await Client.connect({
      workspace: subDir, executable: launch.launcher, timeoutMs: 5000,
      env: { FAKE_MODE: "contract_burst", FAKE_CONTRACT_FIXTURE: CONTRACT_PATH },
    });
    try {
      const sub = await client.subscribeEvents({ sessionId: f.session_id, maxBuffer });
      const ordered = [];
      const deadline = Date.now() + 10_000;
      while (Date.now() < deadline) {
        const ev = (await withTimeout(sub.next(), 5000, "burst next")).value;
        ordered.push(ev);
        let committed = 0;
        let skipped = 0;
        for (const item of ordered) {
          if (isGap(item)) skipped += Number(item.skipped || 0);
          else committed++;
        }
        if (committed + skipped >= count) break;
      }
      let committedCount = 0;
      let skipped = 0;
      let gaps = 0;
      for (const item of ordered) {
        if (isGap(item)) { skipped += Number(item.skipped || 0); gaps++; }
        else committedCount++;
      }
      assert.equal(committedCount + skipped, count);
      assert.ok(gaps > 0);
      let lastOut = 0n;
      const ranges = [];
      const seen = new Set();
      for (const item of ordered) {
        if (isGap(item)) {
          assert.ok(item.after_seq != null);
          if (item.from_seq != null && item.to_seq != null) ranges.push([BigInt(item.from_seq), BigInt(item.to_seq)]);
          continue;
        }
        const seq = BigInt(item.seq);
        assert.ok(!seen.has(seq), `duplicate seq ${seq}`);
        seen.add(seq);
        for (let missing = lastOut + 1n; missing < seq; missing++) {
          assert.ok(ranges.some(([lo, hi]) => lo <= missing && missing <= hi),
            `silent skip at ${missing} before ${seq} (maxBuffer=${maxBuffer})`);
        }
        if (seq > lastOut) lastOut = seq;
      }
      await sub.close();
    } finally {
      await client.close();
      rmSync(subDir, { recursive: true, force: true });
      rmSync(launch.dir, { recursive: true, force: true });
    }
  }
});
