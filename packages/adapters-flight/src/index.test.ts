import assert from "node:assert/strict";
import { test } from "node:test";
import type { ConnectionConfig } from "@omni-sql/ts-types";
import { AdapterError } from "@omni-sql/adapters-core";
import { FlightSqlAdapter, isUpdateStatement, lazyFlightDriver, normalizeFlightEndpoint, type FlightConnectOptions, type FlightConnectionLike, type FlightCursorLike, type FlightDriver } from "./index.ts";

const config: ConnectionConfig = { id: "flight-test", label: "Flight", dialect: "flight-sql", endpoint: "localhost:31337", user: "alice" };
const columns = [{ name: "id", dataType: "Int32", nullable: false }, { name: "name", dataType: "Utf8", nullable: true }];

function cursor(pages: readonly (readonly unknown[][])[], log: { closed: number; requested: number[] }): FlightCursorLike {
  const rows = pages.flat();
  let offset = 0;
  return {
    next: async (maxRows) => {
      log.requested.push(maxRows);
      const page = rows.slice(offset, offset + maxRows);
      offset += page.length;
      return JSON.stringify({ columns, rows: page, done: offset >= rows.length });
    },
    close: async () => { log.closed++; },
  };
}

function fakeDriver(connection: Partial<FlightConnectionLike>, seen: FlightConnectOptions[] = []): FlightDriver {
  return {
    connect: async (options) => {
      seen.push(options);
      return {
        query: async () => { throw new Error("unexpected query"); },
        executeUpdate: async () => { throw new Error("unexpected update"); },
        schemas: async () => "[]",
        tables: async () => "[]",
        ...connection,
      };
    },
  };
}

test("normalizes Flight endpoints and rejects embedded credentials or foreign schemes", () => {
  assert.equal(normalizeFlightEndpoint(" db:31337 "), "grpc://db:31337");
  assert.equal(normalizeFlightEndpoint("GRPC+TLS://db.example:443/"), "grpc+tls://db.example:443");
  assert.throws(() => normalizeFlightEndpoint("grpc://bob:pw@db:1"), /usuário ou senha/);
  assert.throws(() => normalizeFlightEndpoint("postgres://db:5432"), /grpc:\/\//);
  assert.throws(() => normalizeFlightEndpoint("  "), AdapterError);
});

test("detects update statements after leading comments", () => {
  assert.equal(isUpdateStatement("-- note\n/* x */ insert into t values (1)"), true);
  assert.equal(isUpdateStatement("CREATE TABLE t (id int)"), true);
  assert.equal(isUpdateStatement("WITH x AS (SELECT 1) SELECT * FROM x"), false);
  assert.equal(isUpdateStatement("select 'insert'"), false);
});

test("sends a handshake for user/password and a bearer token when there is no user", async () => {
  const seen: FlightConnectOptions[] = [];
  await new FlightSqlAdapter(config, "secret", fakeDriver({}, seen)).connect();
  await new FlightSqlAdapter({ ...config, user: "", options: { timeout: 5, headers: JSON.stringify({ "x-catalog": "main", bad: 1 }) } }, "tok", fakeDriver({}, seen)).connect();
  assert.deepEqual(seen, [
    { endpoint: "grpc://localhost:31337", timeoutMs: 30_000, username: "alice", password: "secret" },
    { endpoint: "grpc://localhost:31337", timeoutMs: 5_000, token: "tok", headers: { "x-catalog": "main" } },
  ]);
});

test("bounds query rows across batches, reports more rows and closes the cursor", async () => {
  const log = { closed: 0, requested: [] as number[] };
  const adapter = new FlightSqlAdapter(config, undefined, fakeDriver({ query: async () => cursor([[[1, "a"], [2, "b"]], [[3, "c"]]], log) }));
  const result = await adapter.runQuery("SELECT id, name FROM t", 2);
  assert.deepEqual(result.columns, columns);
  assert.deepEqual(result.rows, [[1, "a"], [2, "b"]]);
  assert.equal(result.rowsMoreAvailable, true);
  assert.deepEqual(log.requested, [3]);
  assert.equal(log.closed, 1);

  const all = await adapter.runQuery("SELECT id, name FROM t", 10);
  assert.equal(all.rows.length, 3);
  assert.equal(all.rowsMoreAvailable, false);
});

test("routes DML through the update RPC, but never in read-only execution", async () => {
  const updates: string[] = [];
  const log = { closed: 0, requested: [] as number[] };
  const adapter = new FlightSqlAdapter(config, undefined, fakeDriver({
    executeUpdate: async (sql) => { updates.push(sql); return 4; },
    query: async () => cursor([], log),
  }));
  const result = await adapter.runQuery("DELETE FROM t", 10);
  assert.equal(result.rowsAffected, 4);
  assert.deepEqual(updates, ["DELETE FROM t"]);
  await adapter.runReadOnlyQuery("DELETE FROM t", 10);
  assert.deepEqual(updates, ["DELETE FROM t"]);
  assert.equal(log.closed, 1);
});

test("introspects schemas, tables, views and columns from GetTables", async () => {
  const adapter = new FlightSqlAdapter(config, undefined, fakeDriver({
    schemas: async () => JSON.stringify([{ catalog: "memory", schema: "main" }, { catalog: "memory", schema: "staging" }]),
    tables: async () => JSON.stringify([
      { catalog: "memory", schema: "main", name: "orders", type: "BASE TABLE", columns },
      { catalog: "memory", schema: "main", name: "orders_view", type: "VIEW" },
      { catalog: "memory", schema: "staging", name: "raw", type: "TABLE", columns: [] },
    ]),
  }));
  assert.deepEqual(await adapter.listAvailableSchemas(), ["main", "staging"]);
  await adapter.introspect();
  assert.deepEqual(adapter.listTables("main").map((table) => [table.name, table.kind]), [["orders", "table"], ["orders_view", "view"]]);
  assert.deepEqual(adapter.listColumns("main", "orders").map((column) => [column.name, column.dataType, column.nullable, column.ordinalPosition]), [
    ["id", "Int32", false, 1], ["name", "Utf8", true, 2],
  ]);
});

test("streams bounded batches and rejects values that lost 64-bit precision", async () => {
  const log = { closed: 0, requested: [] as number[] };
  const adapter = new FlightSqlAdapter(config, undefined, fakeDriver({ query: async () => cursor([[[1, "a"], [2, "b"], [3, "c"]]], log) }));
  const batches = [];
  for await (const batch of adapter.streamQuery("SELECT * FROM t", { batchSize: 2, signal: new AbortController().signal })) batches.push(batch.rows);
  assert.deepEqual(batches, [[[1, "a"], [2, "b"]], [[3, "c"]]]);
  assert.equal(log.closed, 1);

  const bigint: FlightCursorLike = {
    next: async () => JSON.stringify({ columns: [{ name: "n", dataType: "Int64", nullable: false }], rows: [["9223372036854775807"]], done: true }),
    close: async () => undefined,
  };
  const precise = new FlightSqlAdapter(config, undefined, fakeDriver({ query: async () => bigint }));
  await assert.rejects(async () => { for await (const _ of precise.streamQuery("SELECT n", { batchSize: 10, signal: new AbortController().signal })) { /* drain */ } }, /cast n to text/);
});

test("classifies driver failures without leaking credentials and retries a failed native load", async () => {
  const failing = new FlightSqlAdapter(config, "secret", fakeDriver({ schemas: async () => { throw new Error("status: Unauthenticated, message: \"bad password=secret\""); } }));
  const result = await failing.test();
  assert.equal(result.ok, false);
  assert.doesNotMatch(result.message ?? "", /secret/);

  let attempts = 0;
  const driver = lazyFlightDriver(async () => {
    attempts++;
    if (attempts === 1) throw new Error("addon missing");
    return fakeDriver({});
  });
  await assert.rejects(driver.connect({ endpoint: "grpc://x:1" }), (error: unknown) => error instanceof AdapterError && error.causeTag === "driver-missing");
  await driver.connect({ endpoint: "grpc://x:1" });
  assert.equal(attempts, 2);
});
