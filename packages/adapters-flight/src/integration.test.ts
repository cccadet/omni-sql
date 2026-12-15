import assert from "node:assert/strict";
import { test } from "node:test";
import type { ConnectionConfig } from "@omni-sql/ts-types";
import { FlightSqlAdapter } from "./index.ts";

// Real Arrow Flight SQL server (GizmoSQL/DuckDB, docker/test-dbs: flight-sql)
// through the native napi-rs addon. When enabled, a missing endpoint fails.
const enabled = process.env.OMNI_SQL_RUN_FLIGHT_INTEGRATION === "1";
const endpoint = process.env.OMNI_SQL_FLIGHT_SQL_ENDPOINT;

function adapter(password = process.env.OMNI_SQL_FLIGHT_SQL_PASSWORD ?? "omni"): FlightSqlAdapter {
  assert.ok(endpoint, "OMNI_SQL_FLIGHT_SQL_ENDPOINT is required for the Flight SQL integration");
  const config: ConnectionConfig = { id: "flight-integration", label: "Flight SQL integration", dialect: "flight-sql", endpoint, user: process.env.OMNI_SQL_FLIGHT_SQL_USER ?? "omni" };
  return new FlightSqlAdapter(config, password);
}

test("Flight SQL authenticates, runs bounded queries and keeps values JSON-safe", { skip: !enabled, timeout: 60_000 }, async () => {
  const flight = adapter();
  try {
    assert.equal((await flight.test()).ok, true);
    const result = await flight.runQuery("SELECT id, name, big, amount, created FROM sales.customers ORDER BY id", 2);
    assert.deepEqual(result.columns.map((column) => column.name), ["id", "name", "big", "amount", "created"]);
    assert.equal(result.columns[0]?.dataType, "Int32");
    assert.deepEqual(result.rows, [
      [1, "Ada", "9007199254740993", "10.50", "2026-01-02T03:04:05"],
      [2, "Linus", 2, null, null],
    ]);
    assert.equal(result.rowsMoreAvailable, true);
    const empty = await flight.runQuery("SELECT id FROM sales.customers WHERE id < 0", 10);
    assert.deepEqual(empty.columns.map((column) => column.name), ["id"]);
    assert.deepEqual(empty.rows, []);
    assert.equal(empty.rowsMoreAvailable, false);
  } finally { await flight.close(); }
});

test("Flight SQL writes through the update RPC and introspects schemas, tables, views and columns", { skip: !enabled, timeout: 60_000 }, async () => {
  const flight = adapter();
  const table = `flight_it_${process.pid}`;
  try {
    assert.equal((await flight.runQuery(`CREATE TABLE sales.${table} (id INTEGER, label VARCHAR)`, 10)).rows.length, 0);
    assert.equal((await flight.runQuery(`INSERT INTO sales.${table} VALUES (1, 'a'), (2, 'b')`, 10)).rowsAffected, 2);
    assert.deepEqual((await flight.runQuery(`SELECT count(*) AS n FROM sales.${table}`, 10)).rows, [[2]]);

    assert.ok((await flight.listAvailableSchemas()).includes("sales"));
    await flight.introspect();
    const tables = flight.listTables("sales");
    assert.equal(tables.find((item) => item.name === "customers")?.kind, "table");
    assert.equal(tables.find((item) => item.name === "customer_names")?.kind, "view");
    assert.deepEqual(flight.listColumns("sales", "customers").map((column) => [column.name, column.nullable]), [
      ["id", false], ["name", false], ["big", true], ["amount", true], ["created", true],
    ]);
  } finally {
    await flight.runQuery(`DROP TABLE IF EXISTS sales.${table}`, 10).catch(() => undefined);
    await flight.close();
  }
});

test("Flight SQL streams every row in bounded batches", { skip: !enabled, timeout: 60_000 }, async () => {
  const flight = adapter();
  try {
    // Batches never exceed batchSize; the server's record batch boundaries may split them further.
    const values: unknown[] = [];
    for await (const batch of flight.streamQuery("SELECT range AS n FROM range(2500) ORDER BY n", { batchSize: 1000, signal: new AbortController().signal })) {
      assert.ok(batch.rows.length > 0 && batch.rows.length <= 1000, `batch of ${batch.rows.length} rows`);
      assert.deepEqual(batch.columns.map((column) => column.name), ["n"]);
      values.push(...batch.rows.map((row) => row[0]));
    }
    assert.deepEqual(values, Array.from({ length: 2500 }, (_, index) => index));
  } finally { await flight.close(); }
});

test("Flight SQL reports wrong credentials and unreachable servers as typed failures", { skip: !enabled, timeout: 60_000 }, async () => {
  const denied = await adapter("wrong-password").test();
  assert.equal(denied.ok, false);
  assert.doesNotMatch(denied.message ?? "", /wrong-password/);

  const offline = new FlightSqlAdapter({ id: "flight-offline", label: "offline", dialect: "flight-sql", endpoint: "grpc://127.0.0.1:1", user: "", options: { timeout: 3 } });
  const result = await offline.test();
  assert.equal(result.ok, false);
  assert.match(result.message ?? "", /connect/i);
});
