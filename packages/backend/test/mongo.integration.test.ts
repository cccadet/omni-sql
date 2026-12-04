import test from "node:test";
import assert from "node:assert/strict";
import { BSON, MongoClient } from "mongodb";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { once } from "node:events";
import type { McpBridgeRequest, McpToolName } from "@omni-sql/ts-types";

const dockerIntegration = process.env.OMNI_SQL_RUN_INTEGRATION === "1";
const endpoint = process.env.OMNI_SQL_TEST_MONGO_URI ?? (dockerIntegration ? "mongodb://127.0.0.1:27017/omni_test?authSource=admin" : undefined);
test("HTTP RPC MongoDB connection, metadata, BSON reads, writes and destructive confirmation", { skip: !endpoint }, async () => {
  const token = process.env.OMNI_SQL_AUTH_TOKEN = "mongo-integration-token";
  process.env.OMNI_SQL_MCP_AUTH_TOKEN = "mongo-integration-bridge-token";
  const tempDir = mkdtempSync(join(tmpdir(), "omni-mongo-integration-"));
  process.env.OMNI_SQL_METADATA_DB = join(tempDir, "metadata.db");
  process.env.OMNI_SQL_DEV_KEYRING_FILE = join(tempDir, "keyring.json");
  const { startServer } = await import("../src/index.ts");
  const { closeBackendResources } = await import("../src/handlers.ts");
  const { closeMcpHttp, closeMcpBridge } = await import("../src/mcp-handlers.ts");
  const adminUser = process.env.OMNI_SQL_TEST_MONGO_ADMIN_USER ?? (dockerIntegration ? "omni_root" : undefined);
  const adminPassword = process.env.OMNI_SQL_TEST_MONGO_ADMIN_PASSWORD ?? (dockerIntegration ? "omni_root" : undefined);
  const client = new MongoClient(endpoint!, adminUser ? { auth: { username: adminUser, password: adminPassword ?? "" } } : {});
  await client.connect();
  const db = client.db();
  await db.collection("items").deleteMany({});
  await db.collection("items").insertMany([{ name: "first", data_evento: new Date("2026-10-08T00:00:00Z"), nested: { city: "SP" }, tags: ["a", "b"], id_guia: ["123", "456"] }, { name: "second", price: 10, id_guia: ["789"] }]);
  const user = "omni_mongo_test";
  const password = "p:'/?@";
  await client.db("admin").command({ dropUser: user }).catch(() => undefined);
  await client.db("admin").command({ createUser: user, pwd: password, roles: [{ role: "readWrite", db: db.databaseName }] });
  const authenticatedUri = new URL(endpoint!);
  authenticatedUri.searchParams.set("authSource", "admin");
  const authenticatedEndpoint = authenticatedUri.toString();
  const server = startServer(0);
  await once(server, "listening");
  const address = server.address(); assert.ok(address && typeof address !== "string");
  const port = address.port;
  process.env.OMNI_SQL_PORT = String(port);
  async function rpc(method: string, params: unknown = {}) {
    return await (await fetch(`http://127.0.0.1:${port}/rpc`, { method: "POST", headers: { authorization: `Bearer ${token}`, "content-type": "application/json" }, body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }) })).json() as { result?: Record<string, unknown>; error?: { message: string } };
  }
  const connectionId = "mongo-integration";
  const config = { id: connectionId, label: "Mongo integration", dialect: "mongodb", endpoint: authenticatedEndpoint, user, schemas: [db.databaseName] };
  try {
    assert.equal((await rpc("connection.add", { config, password })).error, undefined);
    assert.equal((await rpc("connection.test", { config })).result?.ok, true);
    const credentials = await rpc("connection.mongoCredentials", { connectionId });
    assert.equal(credentials.result?.password, password);
    assert.equal((await rpc("connection.test", { config, password: "wrong-password" })).result?.ok, false);
    assert.equal((await rpc("metadata.introspect", { connectionId })).error, undefined);
    const metadata = await rpc("metadata.listRelations", { connectionId, includeColumns: true });
    assert.ok((metadata.result?.relations as { name: string }[]).some((relation) => relation.name === "items"));
    const itemMetadata = (metadata.result?.relations as { name: string; columns: { name: string; dataType: string; fields?: { name: string }[] }[] }[]).find((relation) => relation.name === "items")!;
    assert.equal(itemMetadata.columns.find((column) => column.name === "nested")?.fields?.[0]?.name, "city");
    const completions = async (sql: string, cursor = sql.length) => {
      const response = await rpc("completion.get", { connectionId, sql, cursor });
      assert.equal(response.error, undefined, response.error?.message);
      return response.result?.suggestions as { label: string; kind: string }[];
    };
    assert.ok((await completions("SELECT unn")).some((item) => item.label === "unnest"));
    const nestedSql = "SELECT i.nested. FROM items i";
    assert.ok((await completions(nestedSql, nestedSql.indexOf(" FROM"))).some((item) => item.label === "city"));
    if (process.env.OMNI_SQL_TEST_MONGO_CTE === "1") {
      const cteSql = "WITH x AS (SELECT name FROM items) SELECT x. FROM x";
      assert.ok((await completions(cteSql, cteSql.lastIndexOf(" FROM"))).some((item) => item.label === "name"));
    }
    const query = (operation: string, rest = {}) => JSON.stringify({ database: db.databaseName, collection: "items", operation, ...rest });
    await db.collection("items").createIndex({ id_guia: 1 });
    for (const where of ["id_guia = '456'", "list_contains(id_guia, '456')"]) {
      const planned = await rpc("query.mongoSqlPlan", { connectionId, sql: `SELECT * FROM items WHERE ${where}` });
      assert.equal(planned.error, undefined);
      assert.ok(planned.result?.query);
      const found = await rpc("query.run", { connectionId, sql: planned.result.query, limit: 1 });
      assert.equal(found.error, undefined, found.error?.message);
      const columns = found.result?.columns as { name: string; dataType: string }[];
      assert.equal(columns.find(({ name }) => name === "_id")?.dataType, "OBJECTID");
      assert.equal(columns.find(({ name }) => name === "data_evento")?.dataType, "TIMESTAMP");
      assert.equal(columns.find(({ name }) => name === "id_guia")?.dataType, "VARCHAR[]");
      assert.equal((found.result?.rows as unknown[][]).length, 1);
      assert.ok(JSON.stringify(found.result?.rows).includes("first"));
      assert.equal(found.result?.rowsMoreAvailable, false);
      const explanation = await rpc("query.explain", { connectionId, sql: planned.result.query });
      assert.equal(explanation.error, undefined, explanation.error?.message);
      assert.ok(JSON.stringify(explanation.result).includes("IXSCAN"), "array filter must have an index scan in its explain plan");
    }
    assert.equal((await rpc("query.mongoSqlPlan", { connectionId, sql: "SELECT 1" })).result?.query, null);
    const sourceCollection = db.collection("sql_source_cases");
    await sourceCollection.deleteMany({});
    await sourceCollection.insertMany(Array.from({ length: 2000 }, (_, index) => ({
      id_guia: [index === 777 ? "52712827" : String(index)], data_evento: new Date("2026-10-08T12:34:56.123Z"),
      inteiro: BSON.Long.fromString("9223372036854775807"),
      exames: [{ codigos: ["40302040", "extra"], nome_padronizado: "glicose" }, { codigos: ["40301605"], nome_padronizado: "colesterol" }],
    })));
    await sourceCollection.createIndex({ id_guia: 1 });
    const sourceSql = `WITH itens AS (SELECT _id, data_evento, inteiro, unnest(exames) AS exame
      FROM ${db.databaseName}.sql_source_cases WHERE list_contains(id_guia, '52712827'))
      SELECT _id, data_evento, inteiro, exame.codigos[1] AS codigo, exame.nome_padronizado AS descricao FROM itens LIMIT 1`;
    assert.equal((await rpc("query.mongoSqlPlan", { connectionId, sql: sourceSql })).result?.query, null);
    const sourceResult = await rpc("query.mongoSqlSource", { connectionId, sql: sourceSql, explain: true });
    assert.equal(sourceResult.error, undefined, sourceResult.error?.message);
    const source = sourceResult.result?.source as { sql: string; documents: Record<string, unknown>[]; structure: unknown; rowCount: number; nativePlan: string };
    assert.equal(source.rowCount, 1, "the native scan must return only the indexed guide, independent of the final LIMIT");
    assert.match(source.nativePlan, /IXSCAN/);
    assert.match(source.sql, /codigos\[1\]/);
    assert.equal(source.documents[0]?.inteiro, "9223372036854775807");
    assert.equal(source.documents[0]?.data_evento, "2026-10-08T12:34:56.123Z");
    assert.equal(source.documents[0]?.id_guia, undefined, "projection excludes the filter field after server filtering");
    assert.deepEqual(source.structure, [{ _id: "VARCHAR", data_evento: "TIMESTAMP", inteiro: "BIGINT", exames: [{ codigos: ["VARCHAR"], nome_padronizado: "VARCHAR" }] }]);
    const httpToken = "mongo-integration-http-token";
    const http = await rpc("mcp.http.start", { token: httpToken, port: 0 });
    assert.equal(http.error, undefined, http.error?.message);
    const mcpEndpoint = String(http.result?.endpoint);
    let mcpId = 0;
    async function mcp(body: unknown) {
      return fetch(mcpEndpoint, {
        method: "POST",
        headers: { authorization: `Bearer ${httpToken}`, "content-type": "application/json", accept: "application/json, text/event-stream" },
        body: JSON.stringify(body),
      });
    }
    const initialized = await mcp({ jsonrpc: "2.0", id: ++mcpId, method: "initialize", params: { protocolVersion: "2025-03-26", capabilities: {}, clientInfo: { name: "mongo-integration", version: "1" } } });
    assert.equal(initialized.status, 200);
    await initialized.arrayBuffer();
    await (await mcp({ jsonrpc: "2.0", method: "notifications/initialized" })).arrayBuffer();
    // Simulate desktop responses; transport, backend, catalog and MongoDB are real.
    async function callTool(tool: McpToolName, args: unknown, respond: (request: McpBridgeRequest) => Promise<unknown>) {
      await rpc("mcp.ui.next", { listenerId: "mongo-ui" });
      const pending = mcp({ jsonrpc: "2.0", id: ++mcpId, method: "tools/call", params: { name: tool, arguments: args } });
      const next = await rpc("mcp.ui.next", { listenerId: "mongo-ui", waitMs: 2_000 });
      assert.equal(next.error, undefined, next.error?.message);
      const request = next.result as unknown as McpBridgeRequest;
      assert.equal(request.tool, tool);
      const expected = await respond(request);
      const accepted = await rpc("mcp.ui.respond", { listenerId: "mongo-ui", id: request.id, ok: true, result: expected });
      assert.equal(accepted.error, undefined, accepted.error?.message);
      const response = await pending;
      assert.equal(response.status, 200);
      // 2025-era requests are answered as a one-event SSE stream.
      const text = await response.text();
      const data = text.split("\n").find((line) => line.startsWith("data:"));
      const body = JSON.parse(data ? data.slice("data:".length) : text) as { result: { isError?: boolean; structuredContent: unknown } };
      assert.equal(body.result.isError, undefined);
      assert.deepEqual(body.result.structuredContent, expected);
      return expected;
    }
    await callTool("getActiveSql", {}, async () => ({ sql: sourceSql, dialect: "duckdb" }));
    await callTool("getActiveConnectionContext", {}, async () => ({ connectionId, label: config.label, dialect: config.dialect, mcpAccess: "read" }));
    await callTool("getSchemaSummary", {}, async () => ({ connectionId, schemas: [{ name: db.databaseName, relations: [{ name: "items", kind: "table", columns: itemMetadata.columns.map(({ name, dataType }) => ({ name, dataType })) }] }] }));
    const nativeSql = query("find", { filter: { name: "first" } });
    await callTool("getActiveSql", {}, async () => ({ sql: nativeSql, dialect: "mongodb" }));
    await callTool("executeSql", { sql: nativeSql, limit: 1 }, async (request) => {
      const approved = await rpc("mcp.ui.execute", { id: request.id, listenerId: "mongo-ui", connectionId });
      assert.equal(approved.error, undefined, approved.error?.message);
      assert.equal((approved.result?.rows as unknown[][]).length, 1);
      assert.ok(JSON.stringify(approved.result?.rows).includes("first"));
      return approved.result;
    });
    const history = await rpc("mcp.history");
    assert.equal((history.result?.entries as { status: string }[]).filter(({ status }) => status === "completed").length, 5);
    const emptySource = await rpc("query.mongoSqlSource", { connectionId, sql: sourceSql.replace("52712827", "absent") });
    assert.equal(emptySource.error, undefined, emptySource.error?.message);
    assert.equal((emptySource.result?.source as { rowCount: number }).rowCount, 0);
    assert.deepEqual((emptySource.result?.source as { structure: unknown }).structure, source.structure);
    assert.equal((await rpc("query.mongoSqlSource", { connectionId, sql: "SELECT 1" })).result?.source, null);
    const result = await rpc("query.run", { connectionId, sql: query("find", { sort: { name: 1 } }), limit: 1 });
    assert.equal(result.error, undefined); assert.equal(result.result?.rowsMoreAvailable, true);
    const rows = result.result?.rows as unknown[][]; assert.equal(rows.length, 1);
    assert.ok(JSON.stringify(rows).includes("$oid")); assert.ok(JSON.stringify(rows).includes("SP"));
    const documents = result.result?.documents as Record<string, unknown>[];
    assert.equal(documents.length, 1);
    assert.equal(Object.hasOwn(documents[0]!, "price"), false);
    assert.deepEqual(documents[0]!.nested, { city: "SP" });
    assert.deepEqual(documents[0]!.data_evento, { $date: { $numberLong: "1791417600000" } });
    assert.equal((await rpc("query.run", { connectionId, sql: query("insertOne", { document: { name: "third" } }) })).result?.rowsAffected, 1);
    assert.match((await rpc("query.run", { connectionId, sql: query("deleteMany", { filter: {} }) })).error!.message, /confirmation/);
    assert.equal(await db.collection("items").countDocuments(), 3);
    assert.equal((await rpc("query.run", { connectionId, sql: query("updateOne", { filter: { name: "third" }, update: { $set: { name: "updated" } } }), executionRiskAccepted: true })).result?.rowsAffected, 1);
    assert.equal((await rpc("query.run", { connectionId, sql: query("aggregate", { pipeline: [{ $match: { name: "updated" } }] }) })).error, undefined);
    assert.equal((await rpc("query.explain", { connectionId, sql: query("find", { filter: { name: "updated" } }) })).result?.format, "json");
    assert.equal((await rpc("query.run", { connectionId, sql: query("deleteOne", { filter: { name: "updated" } }), executionRiskAccepted: true })).result?.rowsAffected, 1);
    // Exercise the same conversion and execution RPCs used by /mongo.
    const conversionCollection = db.collection("conversion_cases");
    await conversionCollection.deleteMany({});
    await conversionCollection.insertMany([
      { category: "A", value: 10 }, { category: "A", value: 20 },
      { category: "B", value: null }, { category: "B" }, { category: "C", value: 5 },
    ]);
    async function convertAndRun(sql: string) {
      const before = await conversionCollection.countDocuments();
      const converted = await rpc("query.mongoConvert", { connectionId, sql });
      assert.equal(converted.error, undefined, converted.error?.message);
      assert.equal(await conversionCollection.countDocuments(), before, "conversion does not execute");
      const result = await rpc("query.run", { connectionId, sql: converted.result?.query, limit: 100 });
      assert.equal(result.error, undefined, result.error?.message);
      const columns = result.result?.columns as { name: string }[];
      return (result.result?.rows as unknown[][]).map((row) => BSON.EJSON.deserialize(
        Object.fromEntries(columns.map((column, i) => [column.name, row[i]])), { relaxed: true },
      ));
    }
    assert.deepEqual(await convertAndRun("SELECT category AS status, value FROM conversion_cases WHERE value >= 10 ORDER BY value DESC LIMIT 1"), [{ status: "A", value: 20 }]);
    assert.deepEqual(await convertAndRun("SELECT category, COUNT(*) AS total, COUNT(value) AS n, SUM(value) AS soma, AVG(value) AS media, MIN(value) AS minimo, MAX(value) AS maximo FROM conversion_cases GROUP BY category ORDER BY category"), [
      { category: "A", total: 2, n: 2, soma: 30, media: 15, minimo: 10, maximo: 20 },
      { category: "B", total: 2, n: 0, soma: null, media: null, minimo: null, maximo: null },
      { category: "C", total: 1, n: 1, soma: 5, media: 5, minimo: 5, maximo: 5 },
    ]);
    assert.deepEqual(await convertAndRun("SELECT category, COUNT(*) AS total FROM conversion_cases GROUP BY category HAVING COUNT(*) >= 2 ORDER BY total DESC, category LIMIT 1"), [{ category: "A", total: 2 }]);
    assert.deepEqual(await convertAndRun("SELECT COUNT(*) AS total, SUM(value) AS soma FROM conversion_cases WHERE value > 999"), [{ total: 0, soma: null }]);
    assert.deepEqual(await convertAndRun("SELECT category FROM conversion_cases WHERE value IS NULL ORDER BY category"), [{ category: "B" }, { category: "B" }]);
    assert.deepEqual(await convertAndRun("SELECT category FROM conversion_cases WHERE value <> 10 ORDER BY value"), [{ category: "C" }, { category: "A" }]);
    assert.deepEqual(await convertAndRun("SELECT * FROM conversion_cases WHERE value NOT IN (10, NULL)"), []);
    assert.deepEqual(await convertAndRun("SELECT * FROM conversion_cases LIMIT 0"), []);
    assert.match((await rpc("query.mongoConvert", { connectionId, sql: "SELECT * FROM conversion_cases JOIN items ON true" })).error!.message, /não suportada/);
    assert.deepEqual(await convertAndRun("SELECT category FROM conversion_cases GROUP BY category HAVING COUNT(*) >= 2 ORDER BY SUM(value) DESC"), [{ category: "A" }, { category: "B" }]);
    assert.deepEqual(await convertAndRun("SELECT category FROM conversion_cases WHERE NOT (value = 10 OR value IS NULL) ORDER BY value"), [{ category: "C" }, { category: "A" }]);
    await conversionCollection.deleteMany({});
    await conversionCollection.insertMany([
      { id_guia: "old", data_evento: 1, exames: "old", status: "ok" },
      { id_guia: "latest", data_evento: 2, exames: "a", status: "ok" },
      { id_guia: "latest", data_evento: 2, exames: "b", status: "other" },
    ]);
    const latest = "WITH bu AS (SELECT id_guia, data_evento FROM conversion_cases ORDER BY data_evento DESC LIMIT 1) SELECT p.exames FROM conversion_cases p JOIN bu ON p.id_guia = bu.id_guia AND p.data_evento = bu.data_evento";
    assert.deepEqual(await convertAndRun(`${latest} ORDER BY p.exames`), [{ exames: "a" }, { exames: "b" }]);
    assert.deepEqual(await convertAndRun(`${latest} WHERE p.status = 'ok'`), [{ exames: "a" }]);
    assert.deepEqual(await convertAndRun(`${latest} WHERE p.id_guia = 'old'`), []);
    await conversionCollection.insertOne({ id_guia: null, data_evento: 3, exames: "null" });
    assert.deepEqual(await convertAndRun(latest), [], "NULL keys do not join, even to themselves");
    await conversionCollection.deleteMany({});
    assert.deepEqual(await convertAndRun(latest), []);
    await conversionCollection.drop();
    const rejected = await rpc("connection.add", { config: { ...config, endpoint: "mongodb://secret:password@localhost/test" } });
    assert.match(rejected.error!.message, /embedded credentials/);
    assert.ok(!rejected.error!.message.includes("password@"));
  } finally {
    closeMcpBridge();
    await closeMcpHttp();
    await rpc("connection.remove", { connectionId });
    server.close(); await once(server, "close");
    await closeBackendResources();
    await client.close();
    rmSync(tempDir, { recursive: true, force: true });
  }
});
