import assert from "node:assert/strict";
import { once } from "node:events";
import type { Server } from "node:http";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";
import type { McpBridgeRequest, McpHttpStatus, McpToolResultByName } from "@omni-sql/ts-types";

// Backend RPC and HTTP MCP against a real Arrow Flight SQL server (GizmoSQL,
// docker/test-dbs: flight-sql) through the registered FlightSqlAdapter and the
// native addon. When enabled, a missing endpoint fails.
const enabled = process.env.OMNI_SQL_RUN_FLIGHT_INTEGRATION === "1";
const flightEndpoint = process.env.OMNI_SQL_FLIGHT_SQL_ENDPOINT;
const options = { skip: !enabled, timeout: 60_000 };

const directory = await mkdtemp(join(tmpdir(), "omni-flight-mcp-"));
const httpToken = "flight-mcp-http-token";
let base = "";
let endpoint = "";
let nextId = 0;
let server: Server | undefined;
let cleanup: (() => Promise<void>) | undefined;

async function rpc<T>(method: string, params?: unknown): Promise<T> {
  const response = await fetch(`${base}/rpc`, { method: "POST", headers: { "content-type": "application/json", authorization: `Bearer ${process.env.OMNI_SQL_AUTH_TOKEN}` }, body: JSON.stringify({ jsonrpc: "2.0", id: ++nextId, method, params }) });
  const body = await response.json() as { result: T; error?: { message: string } };
  if (body.error) throw new Error(body.error.message);
  return body.result;
}
async function mcp(body: unknown): Promise<Response> {
  return fetch(endpoint, { method: "POST", headers: { accept: "application/json, text/event-stream", "content-type": "application/json", authorization: `Bearer ${httpToken}` }, body: JSON.stringify(body) });
}
async function mcpJson<T>(response: Response): Promise<T> {
  const text = await response.text();
  const data = text.split("\n").find((line) => line.startsWith("data:"));
  return JSON.parse(data ? data.slice("data:".length) : text) as T;
}
/** Sends executeSql over HTTP MCP and lets the desktop side run it on `connectionId`. */
async function executeViaMcp(sql: string, connectionId: string, limit: number) {
  await rpc("mcp.ui.next", { listenerId: "flight-ui" });
  const result = mcp({ jsonrpc: "2.0", id: ++nextId, method: "tools/call", params: { name: "executeSql", arguments: { sql, limit } } })
    .then((response) => mcpJson<{ result: { isError?: boolean; structuredContent?: McpToolResultByName["executeSql"] } }>(response))
    .then((body) => body.result);
  const request = await rpc<McpBridgeRequest>("mcp.ui.next", { listenerId: "flight-ui", waitMs: 5_000 });
  assert.equal(request.tool, "executeSql");
  try {
    const executed = await rpc<McpToolResultByName["executeSql"]>("mcp.ui.execute", { id: request.id, listenerId: "flight-ui", connectionId });
    await rpc("mcp.ui.respond", { id: request.id, listenerId: "flight-ui", ok: true, result: executed });
    return { executed, result: await result };
  } catch (error) {
    await rpc("mcp.ui.respond", { id: request.id, listenerId: "flight-ui", ok: false, error: { code: "rejected", message: "refused" } });
    await result;
    throw error;
  }
}

before(async () => {
  if (!enabled) return;
  assert.ok(flightEndpoint, "OMNI_SQL_FLIGHT_SQL_ENDPOINT is required for the Flight SQL integration");
  process.env.OMNI_SQL_METADATA_DB = join(directory, "metadata.db");
  process.env.OMNI_SQL_DEV_KEYRING_FILE = join(directory, "keyring.json");
  process.env.OMNI_SQL_AUTH_TOKEN = "flight-mcp-desktop";
  process.env.OMNI_SQL_MCP_AUTH_TOKEN = "flight-mcp-bridge";
  const { startServer } = await import("../src/index.ts");
  const { closeBackendResources } = await import("../src/handlers.ts");
  const { closeMcpHttp, closeMcpBridge } = await import("../src/mcp-handlers.ts");
  server = startServer(0);
  await once(server, "listening");
  const address = server.address();
  assert.ok(address && typeof address !== "string");
  process.env.OMNI_SQL_PORT = String(address.port);
  base = `http://127.0.0.1:${address.port}`;
  cleanup = async () => {
    closeMcpBridge();
    await closeMcpHttp();
    server!.closeAllConnections();
    await new Promise<void>((resolve) => server!.close(() => resolve()));
    await closeBackendResources();
  };
  const config = { id: "flight", label: "Flight SQL", dialect: "flight-sql", endpoint: flightEndpoint, user: process.env.OMNI_SQL_FLIGHT_SQL_USER ?? "omni", options: { mcpAccess: "read" } };
  const password = process.env.OMNI_SQL_FLIGHT_SQL_PASSWORD ?? "omni";
  assert.equal((await rpc<{ ok: boolean }>("connection.test", { config, password })).ok, true);
  await rpc("connection.add", { config, password });
  const status = await rpc<McpHttpStatus>("mcp.http.start", { token: httpToken, port: 0 });
  endpoint = status.endpoint!;
  const initialize = await mcp({ jsonrpc: "2.0", id: ++nextId, method: "initialize", params: { protocolVersion: "2025-03-26", capabilities: {}, clientInfo: { name: "flight-mcp-test", version: "1" } } });
  assert.equal(initialize.status, 200);
  await initialize.arrayBuffer();
  await (await mcp({ jsonrpc: "2.0", method: "notifications/initialized" })).arrayBuffer();
});
after(async () => {
  await cleanup?.();
  await rm(directory, { recursive: true, force: true });
});

test("backend RPC runs Flight SQL queries and lists the server's schemas", options, async () => {
  const result = await rpc<{ columns: { name: string }[]; rows: unknown[][]; rowsMoreAvailable: boolean }>("query.run", { connectionId: "flight", sql: "SELECT id, name FROM sales.customers ORDER BY id", limit: 2 });
  assert.deepEqual(result.rows, [[1, "Ada"], [2, "Linus"]]);
  assert.equal(result.rowsMoreAvailable, true);
  const schemas = await rpc<{ schemas: string[] }>("connection.listSchemas", { config: { id: "flight-schemas", label: "x", dialect: "flight-sql", endpoint: flightEndpoint, user: process.env.OMNI_SQL_FLIGHT_SQL_USER ?? "omni" }, password: process.env.OMNI_SQL_FLIGHT_SQL_PASSWORD ?? "omni" });
  assert.ok(schemas.schemas.includes("sales"));
});

test("HTTP MCP executeSql reads a Flight SQL connection with bounded rows", options, async () => {
  const { executed, result } = await executeViaMcp("SELECT id, name FROM sales.customers ORDER BY id", "flight", 2);
  assert.deepEqual(executed.rows, [[1, "Ada"], [2, "Linus"]]);
  assert.equal(executed.truncated, true);
  assert.equal(result.isError, undefined);
  assert.deepEqual(result.structuredContent?.rows, executed.rows);
});

test("HTTP MCP read access refuses writes before they reach the Flight server", options, async () => {
  await assert.rejects(executeViaMcp("DELETE FROM sales.customers", "flight", 10), /read|SELECT/i);
  const count = await rpc<{ rows: unknown[][] }>("query.run", { connectionId: "flight", sql: "SELECT count(*) FROM sales.customers", limit: 1 });
  assert.deepEqual(count.rows, [[3]]);
});
