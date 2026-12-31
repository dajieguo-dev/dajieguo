import assert from "node:assert/strict";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { test } from "node:test";
import { Client, RpcError } from "./index.js";

test("real djg subprocess", { skip: !process.env.DJG_BIN, timeout: 20_000 }, async () => {
  const workspace = await mkdtemp(join(tmpdir(), "djg-node-test-"));
  try {
    const home = join(workspace, "data");
    const config = process.env.DJG_TEST_CONFIG;
    if (config) {
      await mkdir(home);
      await writeFile(join(home, "config.toml"), config);
    }
    const client = await Client.connect({
      workspace, executable: resolve(process.env.DJG_BIN), env: { DAJIEGUO_HOME: home },
    });
    try {
      assert.equal(await client.ping(), true);
      assert.ok(client.capabilities.has("run/cancel"));
      assert.deepEqual(await client.listSessions(), []);
      await assert.rejects(client.createSession(".."), (e) => e instanceof RpcError && e.clientCode === "unauthorized");
      const sessions = await Promise.all([client.createSession(), client.createSession()]);
      assert.equal((await client.listSessions()).length, 2);
      assert.equal((await client.resumeSession(sessions[0].session_id)).session_id, sessions[0].session_id);
      const targets = await Promise.all(sessions.map((s) => client.startRun(s.session_id, "offline")));
      const results = await Promise.all(targets.map((t) => client.waitRun(t, { timeoutMs: 5000 })));
      for (const [i, target] of targets.entries()) {
        assert.match(target.expected_revision, /^\d+$/);
        assert.equal(results[i].run_id, target.run_id);
        assert.equal(results[i].session_id, target.root_session_id);
        assert.equal(results[i].status, config ? "done" : "failed");
        if (config) assert.equal(results[i].text, "loopback reply");
        assert.equal(await client.cancelRun(target), "already_done");
        assert.deepEqual(await client.waitRun(target), results[i]);
      }
      if (config) {
        const session = await client.createSession();
        const target = await client.startRun(session.session_id, "hold");
        await assert.rejects(client.waitRun(target, { timeoutMs: 10 }), /timed out/);
        assert.equal(await client.cancelRun(target), "accepted");
        assert.equal((await client.waitRun(target, { timeoutMs: 5000 })).status, "interrupted");
      }
    } finally {
      await client.close();
    }
    await assert.rejects(client.ping(), /djg closed/);
  } finally {
    await rm(workspace, { recursive: true, force: true });
  }
});

test("missing executable", async () => {
  const workspace = await mkdtemp(join(tmpdir(), "djg-node-test-"));
  try {
    await assert.rejects(Client.connect({ workspace, executable: join(workspace, "missing") }), { code: "ENOENT" });
  } finally {
    await rm(workspace, { recursive: true, force: true });
  }
});
