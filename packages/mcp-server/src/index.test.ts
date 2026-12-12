import assert from "node:assert/strict";
import { once } from "node:events";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { request as httpRequest, type IncomingMessage, type Server as HttpServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { Client, StreamableHTTPClientTransport } from "@modelcontextprotocol/client";
import { SkillsClient } from "@modelcontextprotocol/client/ext/skills";
import { StdioClientTransport } from "@modelcontextprotocol/client/stdio";
import { InMemoryTransport } from "@modelcontextprotocol/server";
import { MCP_MAX_BRIDGE_RESULT_BYTES } from "@omni-sql/ts-types";
import {
  BackendClientError,
  BackendMcpClient,
  BACKEND_TIMEOUT_MS,
  MAX_REQUEST_BYTES,
  MAX_RESPONSE_BYTES,
  mcpToolNames,
  normalizeMcpEndpoint,
  parseRuntimeDescriptor,
  readRuntimeDescriptor,
} from "./backend-client.ts";
import {
  createMcpServer,
  closeStreamableHttpServer,
  createStreamableHttpServer,
  DEFAULT_MCP_HTTP_PORT,
  DESKTOP_UNAVAILABLE_MESSAGE,
  emptyInputSchema,
  getHttpActiveRequestCount,
  getLatestSqlExecutionErrorInputSchema,
  isLoopbackHost,
  main,
  MCP_SERVER_INSTRUCTIONS,
  MCP_SERVER_VERSION,
  type McpToolBackend,
  parseMcpCliMode,
  parseMcpCliOptions,
  proposeSqlEditInputSchema,
  startMcpHttpServer,
  startMcpServer,
} from "./index.ts";
const descriptor = {
  endpoint: "http://127.0.0.1:41920",
  token: "test-token",
  pid: 1234,
  startNonce: "run-1",
};
const httpToken = "http-token";

async function listen(server: HttpServer): Promise<number> {
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const address = server.address();
  assert.ok(address && typeof address !== "string");
  return address.port;
}

async function close(server: HttpServer): Promise<void> {
  if (!server.listening) return;
  server.close();
  await once(server, "close");
}

async function rawPost(
  port: number,
  path: string,
  headers: Record<string, string>,
  body: string,
  method = "POST",
): Promise<{ status: number; body: string }> {
  const request = httpRequest({
    hostname: "127.0.0.1",
    port,
    path,
    method,
    headers,
  });
  request.end(body);
  const [response] = await once(request, "response") as [IncomingMessage];
  response.setEncoding("utf8");
  let responseBody = "";
  for await (const chunk of response) responseBody += chunk;
  return { status: response.statusCode ?? 0, body: responseBody };
}

/** A 2025-era client's first request; the stateless endpoint answers it without a session. */
async function legacyInitialize(port: number, token = httpToken, headers: Record<string, string> = {}): Promise<Response> {
  return fetch(`http://127.0.0.1:${port}/mcp`, {
    method: "POST",
    headers: {
      accept: "application/json, text/event-stream",
      authorization: `Bearer ${token}`,
      "content-type": "application/json",
      ...headers,
    },
    body: JSON.stringify({
      jsonrpc: "2.0",
      id: 1,
      method: "initialize",
      params: {
        protocolVersion: "2025-03-26",
        capabilities: {},
        clientInfo: { name: "test-client", version: "0.0.0" },
      },
    }),
  });
}

async function waitFor(condition: () => boolean, what: string): Promise<void> {
  for (let attempt = 0; attempt < 200 && !condition(); attempt++) await new Promise((resolve) => setTimeout(resolve, 10));
  assert.ok(condition(), `timed out waiting for ${what}`);
}

/** Connects a client to an HTTP server; `modern` negotiates 2026-07-28, otherwise a 2025-era handshake. */
async function connectHttp(port: number, modern: boolean): Promise<Client> {
  const client = new Client({ name: "test-client", version: "0.0.0" }, modern ? { versionNegotiation: { mode: "auto" } } : {});
  await client.connect(new StreamableHTTPClientTransport(new URL(`http://127.0.0.1:${port}/mcp`), {
    requestInit: { headers: { authorization: `Bearer ${httpToken}` } },
  }));
  return client;
}

/** Backend results shaped like the desktop's, so tool output schemas validate them. */
const desktopResults: Record<string, unknown> = {
  getActiveSql: { sql: "select 1", dialect: "postgres" },
  getActiveConnectionContext: { connectionId: "conn-1", label: "Local", dialect: "postgres", mcpAccess: "read", environment: { id: "production", name: "Production" } },
  listConnections: { activeConnectionId: "conn-1", connections: [{ connectionId: "conn-1", label: "Local", dialect: "postgres", mcpAccess: "read" }] },
  getSchemaSummary: { connectionId: "conn-1", schemas: [{ name: "public", relations: [{ name: "orders", kind: "table", columns: [{ name: "id", dataType: "integer" }] }] }], nextOffset: 50 },
  getTableIndexes: { connectionId: "conn-2", indexes: [{ name: "orders_pkey", unique: true, primary: true, columns: ["id"] }] },
  explainSql: { connectionId: "conn-1", textual: "Seq Scan on orders", format: "text" },
  getLatestSqlExecutionError: { error: { message: "column \"nmae\" does not exist", code: "42703", position: { start: 7 } } },
  proposeSqlEdit: { approved: false },
  executeSql: { connectionId: "conn-1", columns: [{ name: "n", dataType: "int4", nullable: false }], rows: [[1]], rowsMoreAvailable: false, elapsedMs: 1, truncated: false },
};

/** Fake desktop backend recording each forwarded call. */
function recordingBackend(): BackendMcpClient & { forwarded: Array<{ tool: string; args: unknown }> } {
  const forwarded: Array<{ tool: string; args: unknown }> = [];
  const client = new BackendMcpClient(descriptor, {
    fetchImpl: async (_input, init) => {
      const body = JSON.parse(String(init?.body)) as { tool: string; args: unknown };
      forwarded.push(body);
      return new Response(JSON.stringify({ result: desktopResults[body.tool] }), { status: 200 });
    },
  });
  return Object.assign(client, { forwarded });
}

/** Backend whose calls stay pending until released or aborted, like an approval dialog left open. */
function pendingBackend(): McpToolBackend & { started: number; aborted: number; release: () => void } {
  const waiting = new Set<() => void>();
  const backend = {
    started: 0,
    aborted: 0,
    release: () => { for (const resolve of waiting) resolve(); waiting.clear(); },
    call<T>(_tool: string, _args: Record<string, unknown>, signal?: AbortSignal): Promise<T> {
      backend.started += 1;
      return new Promise<T>((resolve, reject) => {
        const done = () => resolve(desktopResults.getActiveSql as T);
        waiting.add(done);
        signal?.addEventListener("abort", () => {
          backend.aborted += 1;
          waiting.delete(done);
          reject(new BackendClientError({ code: "unavailable", message: "cancelled" }));
        }, { once: true });
      });
    },
  };
  return backend;
}

test("STDIO remains default and accepts explicit transport selection", async () => {
  assert.deepEqual(
    parseMcpCliOptions(["runtime.json"], {}),
    {
      descriptorPath: "runtime.json",
      transport: "stdio",
      httpHost: "127.0.0.1",
      httpPort: DEFAULT_MCP_HTTP_PORT,
    },
  );
  assert.deepEqual(
    parseMcpCliOptions(["runtime.json", "--transport", "streamable-http"], { OMNI_SQL_MCP_HTTP_TOKEN: httpToken }),
    {
      descriptorPath: "runtime.json",
      transport: "streamable-http",
      httpHost: "127.0.0.1",
      httpPort: DEFAULT_MCP_HTTP_PORT,
      httpToken,
    },
  );
  assert.equal(
    parseMcpCliOptions(["runtime.json"], { OMNI_SQL_MCP_TRANSPORT: "http", OMNI_SQL_MCP_HTTP_TOKEN: httpToken }).transport,
    "streamable-http",
  );
  assert.equal(
    parseMcpCliOptions(["--transport=streamable-http", "--port=0"], {
      OMNI_SQL_MCP_DESCRIPTOR: "runtime.json",
      OMNI_SQL_MCP_HTTP_TOKEN: httpToken,
    }).httpPort,
    0,
  );
  assert.throws(() => parseMcpCliOptions(["runtime.json"], { OMNI_SQL_MCP_TRANSPORT: "websocket" }));
  assert.throws(() => parseMcpCliOptions(["runtime.json", "--host", "0.0.0.0"], {}));
  assert.throws(() => parseMcpCliOptions(["runtime.json"], { OMNI_SQL_MCP_HTTP_HOST: "192.168.1.10" }));
  assert.throws(() => parseMcpCliOptions(["runtime.json", "--transport", "http"], {}));
  assert.equal(isLoopbackHost("127.0.0.2"), true);
  assert.equal(isLoopbackHost("::1"), true);
  assert.equal(isLoopbackHost("0.0.0.0"), false);
});

test("STDIO server serves a 2025-era client the tools, instructions, version and skills", async () => {
  const [clientSide, serverSide] = InMemoryTransport.createLinkedPair();
  const handle = startMcpServer(descriptor, serverSide);
  const client = new Client({ name: "stdio-test", version: "1.0.0" });
  try {
    await client.connect(clientSide);
    assert.deepEqual(client.getServerVersion(), {
      name: "omni-sql",
      title: "omni-sql",
      version: MCP_SERVER_VERSION,
      description: "Local omni-sql desktop SQL IDE: schema, plans and approved SQL execution.",
    });
    assert.equal(client.getInstructions(), MCP_SERVER_INSTRUCTIONS);
    assert.deepEqual((await client.listTools()).tools.map((tool) => tool.name), [...mcpToolNames]);
    const { skills } = await new SkillsClient(client).list();
    assert.deepEqual(skills.map((skill) => skill.uri).sort(), [
      "skill://omni-sql/explore-schema/SKILL.md",
      "skill://omni-sql/fix-failed-query/SKILL.md",
      "skill://omni-sql/optimize-query/SKILL.md",
      "skill://omni-sql/safe-execution/SKILL.md",
    ]);
  } finally {
    await client.close();
    await handle.close();
  }
});

test("skills are complete and readable by a modern client", async () => {
  const backend = recordingBackend();
  const server = createStreamableHttpServer(backend, { httpToken });
  const port = await listen(server);
  const client = await connectHttp(port, true);
  try {
    const skills = new SkillsClient(client);
    assert.equal(skills.supported, true);
    const { skills: entries } = await skills.list();
    for (const entry of entries) {
      // read() verifies size, digest and that the frontmatter matches the listing.
      const file = await skills.read(entry);
      assert.ok(file.body && file.body.length > 200, `${entry.frontmatter.name} has instructions`);
      assert.ok(entry.frontmatter.description.length > 40, `${entry.frontmatter.name} explains when to use it`);
      // Every tool a skill teaches must be a real omni-sql tool.
      for (const [, tool] of file.body.matchAll(/`([a-z][A-Za-z]+)`/gu)) {
        if (/^(get|list|explain|propose|execute)[A-Z]/u.test(tool ?? "")) assert.ok(mcpToolNames.includes(tool as never), `${entry.frontmatter.name} mentions unknown tool ${tool}`);
      }
    }
    assert.deepEqual(backend.forwarded, [], "skills are served locally, never from the desktop");
  } finally {
    await client.close();
    await closeStreamableHttpServer(server);
  }
});

test("CLI and HTTP server option validation reject invalid startup inputs", async () => {
  const client = new BackendMcpClient(descriptor, { fetchImpl: async () => new Response("{}") });
  assert.throws(() => createStreamableHttpServer(client));
  assert.throws(() => createStreamableHttpServer(client, { httpToken: "x".repeat(4_097) }));
  assert.throws(() => createStreamableHttpServer(client, { httpToken, maxConcurrentRequests: 0 }));
  assert.throws(() => createStreamableHttpServer(client, { httpToken, maxConcurrentRequests: 1.5 }));
  assert.throws(() => createStreamableHttpServer(client, { httpToken, port: -1 }));
  assert.throws(() => createStreamableHttpServer(client, { httpToken, port: 65_536 }));
  assert.throws(() => createStreamableHttpServer(client, { httpToken, host: "0.0.0.0" }));
  const server = createStreamableHttpServer(client, { authToken: httpToken, port: 0 });
  await closeStreamableHttpServer(server);

  const httpEnv = { OMNI_SQL_MCP_HTTP_TOKEN: httpToken };
  assert.equal(parseMcpCliOptions(["runtime.json", "--streamable-http"], httpEnv).transport, "streamable-http");
  assert.equal(parseMcpCliOptions(["runtime.json", "--http"], httpEnv).transport, "streamable-http");
  assert.equal(parseMcpCliOptions(["runtime.json", "--http-transport=http"], httpEnv).transport, "streamable-http");
  assert.equal(parseMcpCliOptions(["runtime.json", "--http", "--http-host=localhost"], httpEnv).httpHost, "localhost");
  assert.equal(parseMcpCliOptions(["runtime.json", "--http", "--http-port=65535"], httpEnv).httpPort, 65_535);
  assert.throws(() => parseMcpCliOptions([] as string[], {}));
  assert.throws(() => parseMcpCliOptions(["runtime.json", "other.json"], {}));
  assert.throws(() => parseMcpCliOptions(["runtime.json", "--unknown"], {}));
  assert.throws(() => parseMcpCliOptions(["runtime.json", "--transport"], {}));
  assert.throws(() => parseMcpCliOptions(["runtime.json", "--host"], {}));
  assert.throws(() => parseMcpCliOptions(["runtime.json", "--port"], {}));
  assert.throws(() => parseMcpCliOptions(["runtime.json", "--http", "--port=-1"], httpEnv));
  assert.throws(() => parseMcpCliOptions(["runtime.json", "--http", "--port=65536"], httpEnv));
});

test("HTTP startup binds valid ephemeral listeners and rejects absent token", async () => {
  await assert.rejects(startMcpHttpServer(descriptor, { port: 0 }));
  const server = await startMcpHttpServer(descriptor, { httpToken, port: 0 });
  try {
    const address = server.address();
    assert.ok(address && typeof address !== "string" && address.port > 0);
  } finally {
    await closeStreamableHttpServer(server);
  }
});

test("standalone mode is explicit, descriptor-free and STDIO-only", () => {
  assert.deepEqual(parseMcpCliMode(["--standalone"], {}), { standalone: true, transport: "stdio" });
  assert.deepEqual(parseMcpCliMode([], { OMNI_SQL_MCP_STANDALONE: "1" }), { standalone: true, transport: "stdio" });
  assert.throws(() => parseMcpCliMode([], {}), /runtime descriptor path is required/);
  assert.throws(() => parseMcpCliOptions(["--standalone"], {}), /standalone mode/);
  assert.throws(() => parseMcpCliMode(["--standalone", "runtime.json"], {}), /does not accept a runtime descriptor/);
  assert.throws(() => parseMcpCliMode(["--standalone"], { OMNI_SQL_MCP_DESCRIPTOR: "runtime.json" }));
  assert.throws(() => parseMcpCliMode(["--standalone", "--http"], { OMNI_SQL_MCP_HTTP_TOKEN: httpToken }), /only the stdio/);
  assert.throws(() => parseMcpCliMode(["--standalone"], { OMNI_SQL_MCP_TRANSPORT: "http" }), /only the stdio/);
});

test("standalone CLI answers initialize and tools/list over STDIO and refuses every call", async () => {
  const cliPath = fileURLToPath(new URL("./cli.ts", import.meta.url));
  const transport = new StdioClientTransport({
    command: process.execPath,
    args: [cliPath, "--standalone"],
    stderr: "ignore",
  });
  const client = new Client({ name: "standalone-test", version: "1.0.0" });
  try {
    await client.connect(transport);
    assert.equal(client.getServerVersion()?.name, "omni-sql");
    const { tools } = await client.listTools();
    assert.deepEqual(tools.map((tool) => tool.name), [...mcpToolNames]);
    const executeSql = tools.find((tool) => tool.name === "executeSql");
    assert.ok(executeSql?.inputSchema.properties && "sql" in executeSql.inputSchema.properties);
    assert.equal(executeSql.annotations?.destructiveHint, true);
    // Clients decide what to auto-approve from these hints: only executeSql and proposeSqlEdit may change anything.
    assert.deepEqual(tools.filter((tool) => tool.annotations?.readOnlyHint !== true).map((tool) => tool.name), ["proposeSqlEdit", "executeSql"]);
    assert.ok(tools.every((tool) => tool.outputSchema), "every tool declares its structured output");

    for (const [name, args] of [
      ["executeSql", { sql: "select 1" }],
      ["getActiveConnectionContext", {}],
    ] as const) {
      const result = await client.callTool({ name, arguments: args });
      assert.equal(result.isError, true);
      const [content] = result.content as { type: string; text: string }[];
      assert.deepEqual(JSON.parse(content?.text ?? "null"), {
        code: "unavailable",
        message: DESKTOP_UNAVAILABLE_MESSAGE,
      });
    }
  } finally {
    await client.close();
  }
});

test("advertises exactly nine approved tools and no skills unless given a catalog", async () => {
  const expectedTools = [
    "getActiveSql",
    "getActiveConnectionContext",
    "listConnections",
    "getSchemaSummary",
    "getTableIndexes",
    "explainSql",
    "getLatestSqlExecutionError",
    "proposeSqlEdit",
    "executeSql",
  ];
  const [clientSide, serverSide] = InMemoryTransport.createLinkedPair();
  const server = createMcpServer(new BackendMcpClient(descriptor, { fetchImpl: async () => new Response("{}") }));
  const client = new Client({ name: "tools-test", version: "1.0.0" });
  try {
    await server.connect(serverSide);
    await client.connect(clientSide);
    assert.deepEqual(mcpToolNames, expectedTools);
    assert.deepEqual((await client.listTools()).tools.map((tool) => tool.name), expectedTools);
    assert.equal(new SkillsClient(client).supported, false);
  } finally {
    await client.close();
    await server.close();
  }
});

test("input schemas reject unknown fields and oversized values", () => {
  assert.throws(() => emptyInputSchema.parse({ extra: true }));
  assert.throws(() => getLatestSqlExecutionErrorInputSchema.parse({ extra: true }));
  assert.throws(() => proposeSqlEditInputSchema.parse({ sql: "select 1", rationale: "" }));
  assert.throws(() => proposeSqlEditInputSchema.parse({ sql: "x".repeat(32 * 1024 + 1), rationale: "reason" }));
});

test("descriptor has exact endpoint, token, pid, and startNonce shape", () => {
  const descriptor = {
    endpoint: "http://127.0.0.1:41920",
    token: "capability-token",
    pid: 1234,
    startNonce: "run-nonce",
  };
  assert.deepEqual(
    parseRuntimeDescriptor(descriptor),
    descriptor,
  );
  assert.throws(() => parseRuntimeDescriptor({ endpoint: "https://example.test", token: "secret" }));
  assert.throws(() => parseRuntimeDescriptor({ ...descriptor, endpoint: "http://127.0.0.1:41920/rpc" }));
  assert.throws(() => parseRuntimeDescriptor({ ...descriptor, extra: true }));
  assert.throws(() => parseRuntimeDescriptor({ ...descriptor, mcp_token: "secret" }));
});

test("runtime descriptors accept only local MCP endpoints and bounded files", async () => {
  assert.equal(normalizeMcpEndpoint("https://LOCALHOST:41920"), "https://localhost:41920/mcp");
  for (const endpoint of [
    "ftp://127.0.0.1:41920",
    "http://example.test:41920",
    "http://user@127.0.0.1:41920",
    "http://127.0.0.1:41920?token=secret",
    "http://127.0.0.1:41920/rpc",
  ]) assert.throws(() => normalizeMcpEndpoint(endpoint));

  const directory = await mkdtemp(join(tmpdir(), "omni-sql-mcp-"));
  const descriptorPath = join(directory, "runtime.json");
  const descriptor = { endpoint: "http://localhost:41920", token: "test-token", pid: 1234, startNonce: "run-1" };
  try {
    await writeFile(descriptorPath, JSON.stringify(descriptor));
    assert.deepEqual(await readRuntimeDescriptor(descriptorPath), descriptor);
    await writeFile(descriptorPath, "{");
    await assert.rejects(readRuntimeDescriptor(descriptorPath), /not valid JSON/u);
    await writeFile(descriptorPath, "x".repeat(16 * 1024 + 1));
    await assert.rejects(readRuntimeDescriptor(descriptorPath), /too large/u);
    await assert.rejects(readRuntimeDescriptor(directory), /must be a file/u);
    await assert.rejects(readRuntimeDescriptor(""), /missing or too long/u);
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});

test("backend client posts only approved tool request and unwraps result", async () => {
  let request: Request | undefined;
  const client = new BackendMcpClient(
    { endpoint: "http://127.0.0.1:41920", token: "test-token", pid: 1234, startNonce: "run-1" },
    {
      fetchImpl: async (_input, init) => {
        request = new Request(String(_input), init);
        return new Response(JSON.stringify({ result: { sql: "select 1" } }), { status: 200 });
      },
    },
  );

  const result = await client.call<{ sql: string }>("getActiveSql", {});
  assert.deepEqual(result, { sql: "select 1" });
  assert.equal(request?.method, "POST");
  assert.equal(new URL(request?.url ?? "").pathname, "/mcp");
  assert.equal(request?.headers.get("authorization"), "Bearer test-token");
  const body = await request?.json() as Record<string, unknown>;
  assert.deepEqual(body, { tool: "getActiveSql", args: {} });
  assert.deepEqual(Object.keys(body).sort(), ["args", "tool"]);
  assert.equal("params" in body, false);
});

test("backend client forwards all five approved tools", async () => {
  const called: string[] = [];
  const client = new BackendMcpClient(
    { endpoint: "http://127.0.0.1:41920", token: "test-token", pid: 1234, startNonce: "run-1" },
    {
      fetchImpl: async (_input, init) => {
        const body = JSON.parse(String(init?.body)) as { tool: string };
        called.push(body.tool);
        return new Response(JSON.stringify({ result: body.tool }), { status: 200 });
      },
    },
  );

  for (const tool of mcpToolNames) {
    assert.equal(await client.call(tool, {}), tool);
  }
  assert.deepEqual(called, mcpToolNames);
});

test("response cap includes shared result limit and HTTP envelope overhead", async () => {
  const result = "x".repeat(MCP_MAX_BRIDGE_RESULT_BYTES - 2);
  assert.ok(Buffer.byteLength(JSON.stringify(result), "utf8") <= MCP_MAX_BRIDGE_RESULT_BYTES);
  const body = JSON.stringify({ result });
  assert.ok(Buffer.byteLength(body, "utf8") <= MAX_RESPONSE_BYTES);

  const client = new BackendMcpClient(
    { endpoint: "http://127.0.0.1:41920", token: "test-token", pid: 1234, startNonce: "run-1" },
    { fetchImpl: async () => new Response(body, { status: 200 }) },
  );
  assert.equal(await client.call("getActiveSql", {}), result);
});

test("oversized Content-Length is rejected before stream consumption", async () => {
  let cancelled = false;
  const stream = new ReadableStream<Uint8Array>({
    start(controller) {
      controller.enqueue(new Uint8Array([123, 125]));
    },
    cancel() {
      cancelled = true;
    },
  });
  const client = new BackendMcpClient(
    { endpoint: "http://127.0.0.1:41920", token: "test-token", pid: 1234, startNonce: "run-1" },
    {
      fetchImpl: async () => new Response(stream, {
        status: 200,
        headers: { "content-length": String(MAX_RESPONSE_BYTES + 1) },
      }),
    },
  );

  await assert.rejects(
    client.call("getActiveSql", {}),
    (error: unknown) => error instanceof BackendClientError && error.code === "too_large",
  );
  assert.equal(cancelled, true);
});

test("oversized streamed response is cancelled at cap", async () => {
  let cancelled = false;
  const stream = new ReadableStream<Uint8Array>({
    pull(controller) {
      controller.enqueue(new Uint8Array(MAX_RESPONSE_BYTES + 1));
    },
    cancel() {
      cancelled = true;
    },
  });
  const client = new BackendMcpClient(
    { endpoint: "http://127.0.0.1:41920", token: "test-token", pid: 1234, startNonce: "run-1" },
    { fetchImpl: async () => new Response(stream, { status: 200 }) },
  );

  await assert.rejects(
    client.call("getActiveSql", {}),
    (error: unknown) => error instanceof BackendClientError
      && error.code === "too_large"
      && error.status === 200,
  );
  assert.equal(cancelled, true);
});

test("backend timeout exceeds bridge confirmation timeout", () => {
  assert.ok(BACKEND_TIMEOUT_MS > 120_000);
});

test("backend typed errors map to safe client errors", async () => {
  const client = new BackendMcpClient(
    { endpoint: "http://127.0.0.1:41920", token: "test-token", pid: 1234, startNonce: "run-1" },
    {
      fetchImpl: async () => new Response(JSON.stringify({ error: { code: "STALE_ACTIVE_TAB", message: "tab changed" } }), { status: 409 }),
    },
  );

  await assert.rejects(
    client.call("proposeSqlEdit", { sql: "select 1", rationale: "fix" }),
    (error: unknown) => error instanceof BackendClientError
      && error.code === "conflict"
      && error.status === 409
      && error.message === "tab changed",
  );
});

test("backend client preserves supported success envelopes and rejects malformed responses", async () => {
  for (const [body, expected] of [
    [JSON.stringify({ ok: true, data: { sql: "select 1" } }), { sql: "select 1" }],
    [JSON.stringify({ column: "value" }), { column: "value" }],
  ] as const) {
    const client = new BackendMcpClient(descriptor, { fetchImpl: async () => new Response(body) });
    assert.deepEqual(await client.call("getActiveSql", {}), expected);
  }
  const emptyClient = new BackendMcpClient(descriptor, { fetchImpl: async () => new Response(null) });
  assert.equal(await emptyClient.call("getActiveSql", {}), null);
  const malformedClient = new BackendMcpClient(descriptor, { fetchImpl: async () => new Response("{") });
  await assert.rejects(
    malformedClient.call("getActiveSql", {}),
    (error: unknown) => error instanceof BackendClientError && error.message === "backend returned invalid JSON",
  );
  const invalidLengthClient = new BackendMcpClient(descriptor, {
    fetchImpl: async () => new Response("{}", { headers: { "content-length": "not-a-number" } }),
  });
  await assert.rejects(
    invalidLengthClient.call("getActiveSql", {}),
    (error: unknown) => error instanceof BackendClientError && error.message === "backend returned invalid content length",
  );
});

test("backend client maps backend status and error payloads to its stable error contract", async () => {
  const cases: Array<[number, unknown, BackendClientError["code"]]> = [
    [401, { error: { code: "UNAUTHORIZED", message: "denied" } }, "unauthorized"],
    [422, { error: { code: "validation_error", message: "invalid input" } }, "invalid_request"],
    [404, { error: { code: "NOT_FOUND", message: "missing" } }, "not_found"],
    [413, { error: { code: "TOO_LARGE", message: "large" } }, "too_large"],
    [429, { error: { code: "RATE_LIMITED", message: "slow down" } }, "rate_limited"],
    [503, { error: { code: "TIMEOUT", message: "late" } }, "unavailable"],
    [418, "unexpected", "backend_error"],
  ];
  for (const [status, body, code] of cases) {
    const client = new BackendMcpClient(descriptor, {
      fetchImpl: async () => new Response(JSON.stringify(body), { status }),
    });
    await assert.rejects(
      client.call("getActiveSql", {}),
      (error: unknown) => error instanceof BackendClientError && error.code === code && error.status === status,
    );
  }
  const longMessageClient = new BackendMcpClient(descriptor, {
    fetchImpl: async () => new Response(JSON.stringify({ error: { message: "x".repeat(1_025) } }), { status: 500 }),
  });
  await assert.rejects(
    longMessageClient.call("getActiveSql", {}),
    (error: unknown) => error instanceof BackendClientError && error.message.endsWith("…"),
  );
});

test("backend client rejects unsupported and oversized requests before fetch", async () => {
  let fetched = false;
  const client = new BackendMcpClient(descriptor, {
    fetchImpl: async () => {
      fetched = true;
      return new Response("{}");
    },
  });
  await assert.rejects(client.call("unknown" as "getActiveSql", {}), /unsupported MCP tool/u);
  await assert.rejects(
    client.call("proposeSqlEdit", { sql: "x".repeat(MAX_REQUEST_BYTES) }),
    (error: unknown) => error instanceof BackendClientError && error.code === "too_large",
  );
  assert.equal(fetched, false);
});

test("Streamable HTTP rejects invalid ingress before MCP dispatch", async () => {
  const backend = recordingBackend();
  const server = createStreamableHttpServer(backend, { httpToken });
  const port = await listen(server);
  const endpoint = `http://127.0.0.1:${port}/mcp`;
  const headers = { authorization: `Bearer ${httpToken}`, "content-type": "application/json" };
  try {
    const invalidJson = await fetch(endpoint, { method: "POST", headers, body: "{" });
    assert.equal(invalidJson.status, 400);

    const invalidOrigin = await fetch(endpoint, {
      method: "POST",
      headers: { ...headers, origin: "null" },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize", params: {} }),
    });
    assert.equal(invalidOrigin.status, 400);

    const invalidMethod = await fetch(endpoint, { method: "PUT", headers });
    assert.equal(invalidMethod.status, 405);

    const missingPath = await fetch(`http://127.0.0.1:${port}/other`, { method: "POST", headers });
    assert.equal(missingPath.status, 404);
    assert.deepEqual(backend.forwarded, []);
  } finally {
    await closeStreamableHttpServer(server);
  }
});

test("Streamable HTTP rejects malformed raw ingress headers and chunked oversized bodies", async () => {
  const client = new BackendMcpClient(descriptor, { fetchImpl: async () => new Response("{}") });
  const server = createStreamableHttpServer(client, { httpToken });
  const port = await listen(server);
  const body = JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize", params: {} });
  try {
    const headers = {
      authorization: `Bearer ${httpToken}`,
      "content-type": "application/json",
    };
    assert.equal((await rawPost(port, "/mcp", { ...headers, host: "tunnel.example/path" }, body)).status, 400);
    assert.equal((await rawPost(port, "/mcp", { ...headers, origin: "file:///tmp/mcp" }, body)).status, 400);
    assert.equal((await rawPost(port, "//mcp", headers, body)).status, 400);
    assert.equal((await rawPost(port, "/mcp", { ...headers, "content-length": "-1" }, "")).status, 400);
    const oversized = await rawPost(port, "/mcp", headers, "x".repeat(MAX_REQUEST_BYTES + 1));
    assert.equal(oversized.status, 413);
    assert.match(oversized.body, /request is too large/u);

    // Without Content-Length the cap must hold while streaming, not after buffering everything.
    const chunked = httpRequest({ hostname: "127.0.0.1", port, path: "/mcp", method: "POST", headers: { ...headers, "transfer-encoding": "chunked" } });
    const chunkedResponse = once(chunked, "response") as Promise<[IncomingMessage]>;
    chunked.on("error", () => undefined);
    for (let sent = 0; sent <= MAX_REQUEST_BYTES; sent += 16 * 1024) chunked.write("x".repeat(16 * 1024));
    chunked.end();
    const [response] = await chunkedResponse;
    assert.equal(response.statusCode, 413);
    response.resume();
  } finally {
    await close(server);
  }
});

test("Streamable HTTP is stateless: only POST, and session ids from an earlier server are harmless", async () => {
  const backend = recordingBackend();
  const server = createStreamableHttpServer(backend, { httpToken });
  const port = await listen(server);
  const headers = { authorization: `Bearer ${httpToken}`, "content-type": "application/json", accept: "application/json, text/event-stream" };
  try {
    for (const method of ["GET", "DELETE", "PUT"]) {
      const response = await fetch(`http://127.0.0.1:${port}/mcp`, { method, headers });
      assert.equal(response.status, 405, method);
      assert.equal(response.headers.get("allow"), "POST");
    }
    const initialized = await legacyInitialize(port);
    assert.equal(initialized.status, 200);
    assert.equal(initialized.headers.get("mcp-session-id"), null, "no session is created");
    await initialized.arrayBuffer();
    // A client that kept a session id across an omni-sql restart keeps working.
    const call = await fetch(`http://127.0.0.1:${port}/mcp`, {
      method: "POST",
      headers: { ...headers, "mcp-session-id": "from-before-restart", "mcp-protocol-version": "2025-03-26" },
      body: JSON.stringify({ jsonrpc: "2.0", id: 2, method: "tools/call", params: { name: "getActiveSql", arguments: {} } }),
    });
    assert.equal(call.status, 200);
    assert.match(await call.text(), /select 1/u);
    assert.deepEqual(backend.forwarded, [{ tool: "getActiveSql", args: {} }]);
  } finally {
    await close(server);
  }
});

for (const modern of [false, true]) {
  test(`Streamable HTTP serves a ${modern ? "2026-07-28" : "2025-era"} client and forwards every tool with validated arguments`, async () => {
    const backend = recordingBackend();
    const server = createStreamableHttpServer(backend, { httpToken });
    const port = await listen(server);
    const client = await connectHttp(port, modern);
    try {
      assert.equal(client.getNegotiatedProtocolVersion(), modern ? "2026-07-28" : "2025-11-25");
      assert.equal(client.getServerVersion()?.version, MCP_SERVER_VERSION);
      assert.equal(client.getInstructions(), MCP_SERVER_INSTRUCTIONS);
      assert.deepEqual((await client.listTools()).tools.map((tool) => tool.name), [...mcpToolNames]);
      const calls = [
        ["getActiveSql", {}],
        ["getActiveConnectionContext", {}],
        ["listConnections", {}],
        ["getSchemaSummary", { schema: "public", offset: 0, limit: 50 }],
        ["getTableIndexes", { connectionId: "conn-2", schema: "public", table: "orders" }],
        ["explainSql", { sql: "SELECT * FROM orders" }],
        ["getLatestSqlExecutionError", {}],
        ["proposeSqlEdit", { sql: "SELECT 1", rationale: "Use a literal" }],
        ["executeSql", { sql: "SELECT 1", limit: 10 }],
      ] as const;
      for (const [name, args] of calls) {
        const result = await client.callTool({ name, arguments: args });
        // Output schemas must accept what the desktop really returns, or clients get errors instead of data.
        assert.equal(result.isError, undefined, `${name}: ${JSON.stringify(result.content)}`);
        assert.deepEqual(result.structuredContent, desktopResults[name], name);
        assert.deepEqual(result.content, [{ type: "text", text: JSON.stringify(desktopResults[name]) }], name);
      }
      const rejected = await client.callTool({ name: "listConnections", arguments: { connectionId: "conn-2" } });
      assert.equal(rejected.isError, true);
      const outOfRange = await client.callTool({ name: "executeSql", arguments: { sql: "SELECT 1", limit: 1_001 } });
      assert.equal(outOfRange.isError, true);
      assert.deepEqual(backend.forwarded, calls.map(([tool, args]) => ({ tool, args })), "invalid calls never reach the desktop");
    } finally {
      await client.close();
      await close(server);
    }
  });
}

test("Streamable HTTP exposes backend failures as safe tool errors", async () => {
  const client = new BackendMcpClient(descriptor, {
    fetchImpl: async () => new Response(JSON.stringify({
      error: { code: "unavailable", message: "backend is starting" },
    }), { status: 503 }),
  });
  const server = createStreamableHttpServer(client, { httpToken });
  const port = await listen(server);
  const mcpClient = await connectHttp(port, true);

  try {
    const result = await mcpClient.callTool({ name: "getActiveSql", arguments: {} });
    assert.equal(result.isError, true);
    assert.deepEqual(result.content, [{
      type: "text",
      text: JSON.stringify({ code: "unavailable", message: "backend is starting" }),
    }]);
  } finally {
    await mcpClient.close();
    await close(server);
  }
});

test("Streamable HTTP rejects missing authorization and oversized payloads", async () => {
  const client = new BackendMcpClient(descriptor, { fetchImpl: async () => new Response("{}") });
  const server = createStreamableHttpServer(client, { httpToken });
  const port = await listen(server);
  try {
    const unauthorized = await fetch(`http://127.0.0.1:${port}/mcp`, {
      method: "POST",
      headers: { accept: "application/json, text/event-stream", "content-type": "application/json" },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize", params: {} }),
    });
    assert.equal(unauthorized.status, 401);

    const oversized = await fetch(`http://127.0.0.1:${port}/mcp`, {
      method: "POST",
      headers: {
        accept: "application/json, text/event-stream",
        authorization: `Bearer ${httpToken}`,
        "content-type": "application/json",
      },
      body: "x".repeat(MAX_REQUEST_BYTES + 1),
    });
    assert.equal(oversized.status, 413);
  } finally {
    await close(server);
  }
});

test("Streamable HTTP keeps fixed path and accepts tunnel-forwarded host and origin", async () => {
  const client = new BackendMcpClient(descriptor, { fetchImpl: async () => new Response("{}") });
  const server = createStreamableHttpServer(client, { httpToken });
  const port = await listen(server);
  try {
    const wrongPath = await fetch(`http://127.0.0.1:${port}/mcp/`, {
      method: "POST",
      headers: { authorization: `Bearer ${httpToken}`, "content-type": "application/json" },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize", params: {} }),
    });
    assert.equal(wrongPath.status, 404);

    const tunneled = await legacyInitialize(port, httpToken, {
      host: "mcp-tunnel.example",
      origin: "https://chatgpt.example",
    });
    assert.equal(tunneled.status, 200);
    await tunneled.arrayBuffer();
  } finally {
    await closeStreamableHttpServer(server);
  }
});

test("concurrent requests are bounded, counted, and the slot frees when a request ends", async () => {
  const backend = pendingBackend();
  const server = createStreamableHttpServer(backend, { httpToken, maxConcurrentRequests: 1 });
  const port = await listen(server);
  const callBody = JSON.stringify({ jsonrpc: "2.0", id: 2, method: "tools/call", params: { name: "getActiveSql", arguments: {} } });
  const headers = { authorization: `Bearer ${httpToken}`, "content-type": "application/json", accept: "application/json, text/event-stream", "mcp-protocol-version": "2025-03-26" };
  try {
    const first = fetch(`http://127.0.0.1:${port}/mcp`, { method: "POST", headers, body: callBody });
    await waitFor(() => backend.started === 1, "the first call to reach the desktop");
    assert.equal(getHttpActiveRequestCount(server), 1);
    const rejected = await fetch(`http://127.0.0.1:${port}/mcp`, { method: "POST", headers, body: callBody });
    assert.equal(rejected.status, 429);
    assert.match(await rejected.text(), /capacity reached/u);
    assert.equal(backend.started, 1, "the rejected request never reached the desktop");

    backend.release();
    assert.equal((await first).status, 200);
    await waitFor(() => getHttpActiveRequestCount(server) === 0, "the slot to free");
    const next = await legacyInitialize(port);
    assert.equal(next.status, 200);
    await next.arrayBuffer();
  } finally {
    await closeStreamableHttpServer(server);
  }
});

test("a client that abandons a tool call cancels the pending desktop request", async () => {
  const backend = pendingBackend();
  const server = createStreamableHttpServer(backend, { httpToken });
  const port = await listen(server);
  const controller = new AbortController();
  try {
    const pending = fetch(`http://127.0.0.1:${port}/mcp`, {
      method: "POST",
      headers: { authorization: `Bearer ${httpToken}`, "content-type": "application/json", accept: "application/json, text/event-stream", "mcp-protocol-version": "2025-03-26" },
      body: JSON.stringify({ jsonrpc: "2.0", id: 2, method: "tools/call", params: { name: "executeSql", arguments: { sql: "DELETE FROM orders" } } }),
      signal: controller.signal,
    }).catch((error: unknown) => error);
    await waitFor(() => backend.started === 1, "the call to reach the desktop");
    controller.abort();
    await pending;
    // Without this, an approval dialog for a call nobody waits for could still run the SQL.
    await waitFor(() => backend.aborted === 1, "the desktop request to be aborted");
    await waitFor(() => getHttpActiveRequestCount(server) === 0, "the slot to free");
  } finally {
    await closeStreamableHttpServer(server);
  }
});

test("HTTP ingress token is separate from descriptor backend token", async () => {
  const client = new BackendMcpClient(descriptor, { fetchImpl: async () => new Response("{}") });
  const server = createStreamableHttpServer(client, { httpToken });
  const port = await listen(server);
  try {
    const response = await fetch(`http://127.0.0.1:${port}/mcp`, {
      method: "POST",
      headers: { authorization: `Bearer ${descriptor.token}`, "content-type": "application/json" },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize", params: {} }),
    });
    assert.equal(response.status, 401);
  } finally {
    await closeStreamableHttpServer(server);
  }
});

test("graceful HTTP close aborts in-flight calls and releases the listener", async () => {
  const backend = pendingBackend();
  const server = createStreamableHttpServer(backend, { httpToken });
  const port = await listen(server);
  const pending = fetch(`http://127.0.0.1:${port}/mcp`, {
    method: "POST",
    headers: { authorization: `Bearer ${httpToken}`, "content-type": "application/json", accept: "application/json, text/event-stream", "mcp-protocol-version": "2025-03-26" },
    body: JSON.stringify({ jsonrpc: "2.0", id: 2, method: "tools/call", params: { name: "executeSql", arguments: { sql: "SELECT 1" } } }),
  }).catch((error: unknown) => error);
  await waitFor(() => backend.started === 1, "the call to reach the desktop");
  await closeStreamableHttpServer(server);
  await pending;
  assert.equal(server.listening, false);
  await waitFor(() => backend.aborted === 1, "the in-flight desktop request to be aborted");
  // Closing twice is safe (the backend may stop HTTP while shutting down).
  await closeStreamableHttpServer(server);
});

test("HTTP host and origin allowlists restrict ingress and allow the configured tunnel", async () => {
  const client = new BackendMcpClient(descriptor, { fetchImpl: async () => new Response("{}") });
  const server = createStreamableHttpServer(client, { httpToken, allowedHosts: ["127.0.0.1:0", "tunnel.example"], allowedOrigins: ["https://tunnel.example"] });
  const port = await listen(server);
  try {
    const headers = { authorization: `Bearer ${httpToken}`, "content-type": "application/json" };
    const badHost = await rawPost(port, "/mcp", { ...headers, host: "evil.example" }, "{}");
    assert.equal(badHost.status, 403);
    const badOrigin = await rawPost(port, "/mcp", { ...headers, origin: "https://evil.example" }, "{}");
    assert.equal(badOrigin.status, 403);
    for (const allowed of [{ host: "tunnel.example", origin: "https://tunnel.example" }, { host: `127.0.0.1:${port}` }] as Record<string, string>[]) {
      const response = await legacyInitialize(port, httpToken, allowed);
      assert.equal(response.status, 200, JSON.stringify(allowed));
      await response.arrayBuffer();
    }
  } finally { await closeStreamableHttpServer(server); }
});

test("CLI startup failures produce a diagnostic and a failing exit code", async (t) => {
  const previousArgs = process.argv;
  const previousExitCode = process.exitCode;
  const diagnostic = t.mock.method(process.stderr, "write", () => true);
  try {
    process.argv = [process.execPath, fileURLToPath(new URL("./cli.ts", import.meta.url))];
    await import("./cli.ts");
    await new Promise((resolve) => setImmediate(resolve));
    assert.equal(process.exitCode, 1);
    assert.match(String(diagnostic.mock.calls[0]?.arguments[0]), /\[omni-sql-mcp\] runtime descriptor path is required/);
  } finally {
    process.argv = previousArgs;
    process.exitCode = previousExitCode;
    diagnostic.mock.restore();
  }
});

test("tool errors never leak unexpected backend failure details", async () => {
  const [clientSide, serverSide] = InMemoryTransport.createLinkedPair();
  const server = createMcpServer({ call: async () => { throw new Error("connect ECONNREFUSED postgres://admin:s3cret@db.internal"); } });
  const client = new Client({ name: "errors-test", version: "1.0.0" });
  try {
    await server.connect(serverSide);
    await client.connect(clientSide);
    const result = await client.callTool({ name: "explainSql", arguments: { sql: "SELECT 1" } });
    assert.equal(result.isError, true);
    assert.deepEqual(result.content, [{ type: "text", text: JSON.stringify({ code: "backend_error", message: "MCP backend request failed" }) }]);
  } finally {
    await client.close();
    await server.close();
  }
});

test("backend client cancels with the caller and reports an unreachable desktop as unavailable", async () => {
  let fetchSignal: AbortSignal | undefined;
  const hangingFetch: typeof fetch = (_input, init) => new Promise<Response>((_resolve, reject) => {
    fetchSignal = init?.signal ?? undefined;
    fetchSignal?.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError")), { once: true });
  });
  const hanging = new BackendMcpClient(descriptor, { fetchImpl: hangingFetch });
  const caller = new AbortController();
  const pending = hanging.call("executeSql", { sql: "SELECT 1" }, caller.signal);
  await waitFor(() => fetchSignal !== undefined, "the backend request");
  caller.abort();
  await assert.rejects(pending, (error: unknown) => error instanceof BackendClientError && error.code === "unavailable");
  assert.equal(fetchSignal?.aborted, true, "the desktop request is cancelled, not left running");

  const timedOut = new BackendMcpClient(descriptor, { timeoutMs: 10, fetchImpl: hangingFetch });
  await assert.rejects(timedOut.call("getActiveSql", {}), /backend request timed out/u);

  const refused = new BackendMcpClient(descriptor, { fetchImpl: async () => { throw new TypeError("fetch failed"); } });
  await assert.rejects(refused.call("getActiveSql", {}), (error: unknown) => error instanceof BackendClientError
    && error.code === "unavailable" && error.message === "backend is unavailable");
});

test("HTTP startup on a busy port fails cleanly", async () => {
  const blocker = await startMcpHttpServer(descriptor, { httpToken, port: 0 });
  const address = blocker.address();
  assert.ok(address && typeof address !== "string");
  try {
    await assert.rejects(startMcpHttpServer(descriptor, { httpToken, port: address.port }), /EADDRINUSE/u);
  } finally {
    await closeStreamableHttpServer(blocker);
  }
});

test("CLI HTTP mode serves MCP and shuts down gracefully on SIGTERM", async (t) => {
  const directory = await mkdtemp(join(tmpdir(), "omni-sql-mcp-cli-"));
  const descriptorPath = join(directory, "runtime.json");
  await writeFile(descriptorPath, JSON.stringify(descriptor));
  const stderr = t.mock.method(process.stderr, "write", () => true);
  const signalListeners = process.listenerCount("SIGTERM");
  try {
    await main([descriptorPath, "--http", "--port=0"], { OMNI_SQL_MCP_HTTP_TOKEN: httpToken });
    const listening = stderr.mock.calls.map((call) => String(call.arguments[0])).find((line) => line.includes("Streamable HTTP listening"));
    const port = Number(listening?.match(/:(\d+)\/mcp/u)?.[1]);
    assert.ok(port > 0, listening);
    const response = await legacyInitialize(port);
    assert.equal(response.status, 200);
    await response.arrayBuffer();

    process.emit("SIGTERM");
    await waitFor(() => process.listenerCount("SIGTERM") === signalListeners, "signal handlers to be removed");
    await assert.rejects(legacyInitialize(port), "the listener is closed");
  } finally {
    stderr.mock.restore();
    await rm(directory, { recursive: true, force: true });
  }
});
