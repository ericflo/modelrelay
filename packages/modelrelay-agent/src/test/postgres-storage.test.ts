import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { PGlite } from "@electric-sql/pglite";
import { BACKGROUND_CONTEXT } from "@earendil-works/chord/context";
import { createModels } from "@earendil-works/pi-ai";
import { createRegistry, Harness } from "@earendil-works/pi-durable";
import {
  createStorageConformance,
  type StorageConformanceAssertions,
} from "@earendil-works/pi-durable/testing";
import { Pool } from "pg";
import { pgPoolAdapter, PostgresStorage } from "../postgres-storage.js";
import { pgliteAdapter } from "./pglite-helper.js";

describe("pgPoolAdapter", () => {
  it("handles idle disconnects on an owned pool and propagates query failures", async () => {
    const pool = new Pool();
    const db = pgPoolAdapter(pool, { ownsPool: true });
    try {
      assert.doesNotThrow(() => pool.emit("error", new Error("idle disconnect")));
      const failure = new Error("query failed");
      Object.assign(pool, { query: async () => { throw failure; } });
      await assert.rejects(db.query("SELECT 1"), failure);
    } finally {
      await db.close?.();
    }
  });

  it("leaves idle error handling to the owner of a shared pool", async () => {
    const pool = new Pool();
    pgPoolAdapter(pool, { ownsPool: false });
    assert.equal(pool.listenerCount("error"), 0);
    await pool.end();
  });
});

function partialMatch(actual: unknown, expected: unknown): boolean {
  if (expected === actual) return true;
  if (expected === null || actual === null || typeof expected !== "object" || typeof actual !== "object") {
    return false;
  }
  if (Array.isArray(expected)) {
    if (!Array.isArray(actual) || actual.length !== expected.length) return false;
    return expected.every((item, i) => partialMatch(actual[i], item));
  }
  for (const [k, v] of Object.entries(expected as Record<string, unknown>)) {
    if (!partialMatch((actual as Record<string, unknown>)[k], v)) return false;
  }
  return true;
}

const assertions: StorageConformanceAssertions = {
  ok(value, message) {
    assert.ok(value, message);
  },
  strictEqual(actual, expected) {
    assert.strictEqual(actual, expected);
  },
  deepEqual(actual, expected) {
    assert.deepStrictEqual(actual, expected);
  },
  partialDeepEqual(actual, expected) {
    assert.ok(
      partialMatch(actual, expected),
      `Expected ${JSON.stringify(actual)} to partially match ${JSON.stringify(expected)}`,
    );
  },
  greaterThan(actual, expected) {
    assert.ok(actual > expected, `Expected ${actual} > ${expected}`);
  },
  async rejects(operation, messageIncludes) {
    await assert.rejects(operation, (err: unknown) => {
      const msg = err instanceof Error ? err.message : String(err);
      assert.ok(
        msg.toLowerCase().includes(messageIncludes.toLowerCase()),
        `Expected error "${msg}" to include "${messageIncludes}"`,
      );
      return true;
    });
  },
};

// Share one PGlite Postgres engine across conformance cases using unique namespaces
// so the entire official pi-durable conformance suite runs quickly against real Postgres!
const sharedPg = new PGlite();
let nsSeq = 0;

const conformanceCases = createStorageConformance({
  assertions,
  async withStorage(use) {
    const namespace = `conformance_${++nsSeq}`;
    const pool = pgliteAdapter(sharedPg, { ownsDb: false });
    const storage = await PostgresStorage.open(pool, { namespace, ownsPool: false });
    try {
      await use(storage);
    } finally {
      await storage.close(BACKGROUND_CONTEXT).catch(() => {});
    }
  },
});

describe("PostgresStorage — official @earendil-works/pi-durable Storage conformance suite", () => {
  for (const testCase of conformanceCases) {
    it(testCase.name, async () => {
      await testCase.run();
    });
  }

  it("counts all root compactions past 2,000 entries and advances once per new head", async () => {
    const pool = pgliteAdapter(sharedPg, { ownsDb: false });
    const namespace = "ledger";
    const storage = await PostgresStorage.open(pool, { namespace });
    const harness = await Harness.open(
      storage, { models: createModels(), registry: createRegistry() }, BACKGROUND_CONTEXT,
    );
    const root = await harness.root(BACKGROUND_CONTEXT);
    const read = () => storage.inspectRootLedger(root.id);
    assert.equal((await read()).compactionCount, 0);
    // Only the first two head markers are compactions. A reset is a different kind.
    await pool.query(
      `INSERT INTO mr_agent_durable_entries (namespace, id, conversation_id, head, commit_seq, record)
       SELECT $1, n, $2, CASE WHEN n <= 12 THEN n-1 END, n,
         CASE WHEN n <= 11 THEN '{"kind":"pi.compaction"}'
              WHEN n = 12 THEN '{"kind":"pi.reset"}' ELSE '{"kind":"pi.user"}' END
       FROM generate_series(10, 2030) n`,
      [namespace, root.id],
    );
    const initial = { latestEntryId: 2030, latestCompactionId: 11, compactionCount: 2 };
    assert.deepEqual(await read(), initial);
    assert.deepEqual(await read(), initial);
    await pool.query(
      `INSERT INTO mr_agent_durable_entries (namespace, id, conversation_id, head, commit_seq, record)
       VALUES ($1, 2031, $2, 2020, 2031, '{"kind":"pi.compaction"}'),
              ($1, 2032, $3, 2020, 2032, '{"kind":"pi.compaction"}'),
              ('other-ledger', 2033, $2, 2020, 2033, '{"kind":"pi.compaction"}')`,
      [namespace, root.id, root.id + 1],
    );
    const advanced = { latestEntryId: 2031, latestCompactionId: 2031, compactionCount: 3 };
    assert.deepEqual(await Promise.all([read(), read()]), [advanced, advanced]);
    await harness.close(BACKGROUND_CONTEXT);
    const reopened = await PostgresStorage.open(pool, { namespace });
    assert.deepEqual(await reopened.inspectRootLedger(root.id), advanced);
    await reopened.close(BACKGROUND_CONTEXT);
  });

  it("isolates multiple accounts in shared Postgres tables and persists across reopen", async () => {
    const pool = pgliteAdapter(sharedPg, { ownsDb: false });
    const storageA = await PostgresStorage.open(pool, { namespace: "acct-alpha" });
    const storageB = await PostgresStorage.open(pool, { namespace: "acct-beta" });

    const harnessA = await Harness.open(
      storageA,
      { models: createModels(), registry: createRegistry() },
      BACKGROUND_CONTEXT,
    );
    const harnessB = await Harness.open(
      storageB,
      { models: createModels(), registry: createRegistry() },
      BACKGROUND_CONTEXT,
    );

    const rootA = await harnessA.root(BACKGROUND_CONTEXT);
    const rootB = await harnessB.root(BACKGROUND_CONTEXT);

    await rootA.configure(
      { model: { provider: "modelrelay", modelId: "model-a" } },
      BACKGROUND_CONTEXT,
    );
    await rootB.configure(
      { model: { provider: "modelrelay", modelId: "model-b" } },
      BACKGROUND_CONTEXT,
    );

    await harnessA.close(BACKGROUND_CONTEXT);
    await harnessB.close(BACKGROUND_CONTEXT);

    // Reopen both accounts from the exact same Postgres tables.
    const storageA2 = await PostgresStorage.open(pool, { namespace: "acct-alpha" });
    const storageB2 = await PostgresStorage.open(pool, { namespace: "acct-beta" });
    const harnessA2 = await Harness.open(
      storageA2,
      { models: createModels(), registry: createRegistry() },
      BACKGROUND_CONTEXT,
    );
    const harnessB2 = await Harness.open(
      storageB2,
      { models: createModels(), registry: createRegistry() },
      BACKGROUND_CONTEXT,
    );

    const agentA = await (await harnessA2.root(BACKGROUND_CONTEXT)).agent(BACKGROUND_CONTEXT);
    const agentB = await (await harnessB2.root(BACKGROUND_CONTEXT)).agent(BACKGROUND_CONTEXT);
    assert.equal(agentA.model?.modelId, "model-a");
    assert.equal(agentB.model?.modelId, "model-b");

    await harnessA2.close(BACKGROUND_CONTEXT);
    await harnessB2.close(BACKGROUND_CONTEXT);
    await sharedPg.close();
  });
});
