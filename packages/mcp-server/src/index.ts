import { timingSafeEqual } from "node:crypto";
import { createServer, type IncomingMessage, type Server as HttpServer, type ServerResponse } from "node:http";
import { isIP } from "node:net";
import { createMcpHandler, McpServer, type McpHttpHandler, type Transport } from "@modelcontextprotocol/server";
import type { SkillCatalog } from "@modelcontextprotocol/server/ext/skills";
import { serveStdio, type StdioServerHandle } from "@modelcontextprotocol/server/stdio";
import { toNodeHandler, type NodeMcpRequestHandler } from "@modelcontextprotocol/node";
import { z } from "zod";
import { MCP_DEFAULT_QUERY_LIMIT, MCP_MAX_QUERY_LIMIT } from "@omni-sql/ts-types";
import {
  BackendClientError,
  BackendMcpClient,
  MAX_CONNECTION_ID_BYTES,
  type McpToolName,
  MAX_REQUEST_BYTES,
  MAX_RATIONALE_BYTES,
  MAX_SQL_BYTES,
  MAX_TOKEN_LENGTH,
  readRuntimeDescriptor,
  type RuntimeDescriptor,
} from "./backend-client.ts";
import { loadOmniSqlSkills } from "./skills.ts";

export { BackendClientError, BackendMcpClient, mcpToolNames, readRuntimeDescriptor } from "./backend-client.ts";
export type { RuntimeDescriptor } from "./backend-client.ts";
export { loadOmniSqlSkills, OMNI_SQL_SKILL_FILES } from "./skills.ts";

export type McpTransportMode = "stdio" | "streamable-http";

export interface StreamableHttpServerOptions {
  host?: string;
  port?: number;
  httpToken?: string;
  /** @deprecated Use httpToken. Kept for callers of initial Streamable HTTP API. */
  authToken?: string;
  /** Requests served at once; further requests get 503 until one finishes. */
  maxConcurrentRequests?: number;
  allowedOrigins?: readonly string[];
  allowedHosts?: readonly string[];
}

export const DEFAULT_MCP_HTTP_HOST = "127.0.0.1";
export const DEFAULT_MCP_HTTP_PORT = 41922;
export const MCP_HTTP_PATH = "/mcp";
export const DEFAULT_MCP_HTTP_MAX_CONCURRENT_REQUESTS = 16;

declare const __OMNI_SQL_VERSION__: string | undefined;
/** Release version injected by build.mjs; source runs (tests, dev) report a dev version. */
export const MCP_SERVER_VERSION = typeof __OMNI_SQL_VERSION__ === "string" && __OMNI_SQL_VERSION__
  ? __OMNI_SQL_VERSION__
  : "0.0.0-dev";

export const MCP_SERVER_INSTRUCTIONS = [
  "omni-sql exposes the user's local omni-sql desktop SQL IDE and its database connections.",
  "Start with listConnections or getActiveConnectionContext and check each connection's environment and mcpAccess before acting; be conservative on production.",
  "Use getSchemaSummary (filtered and paged), getTableIndexes and explainSql to understand the database before writing SQL; they never change data.",
  "executeSql always waits for the user's approval in the desktop, may modify data and is row- and byte-limited: pass a small limit and read rowsMoreAvailable/truncated.",
  "To change the SQL in the user's editor, use proposeSqlEdit; the user accepts or rejects it and it never executes anything.",
  "Clients that support MCP skills can load the omni-sql skills for complete workflows (safe execution, fixing a failed query, optimizing a query, exploring a schema).",
].join(" ");

/** Tool, prompt and resource lists are static for the life of the process. */
const LIST_CACHE_TTL_MS = 60 * 60 * 1_000;

export function isLoopbackHost(host: string): boolean {
  const normalized = host.toLowerCase();
  if (normalized === "localhost") return true;
  const ipVersion = isIP(normalized);
  if (ipVersion === 4) return normalized.split(".")[0] === "127";
  return ipVersion === 6 && normalized === "::1";
}

function requireLoopbackHost(host: string): void {
  if (!isLoopbackHost(host)) {
    throw new Error("MCP HTTP host must be loopback (127.0.0.0/8, ::1, or localhost)");
  }
}

const boundedText = (maxBytes: number, name: string) =>
  z.string()
    .min(1, `${name} must not be empty`)
    .refine((value) => Buffer.byteLength(value, "utf8") <= maxBytes, `${name} is too large`);

export const emptyInputSchema = z.object({}).strict();
export const getLatestSqlExecutionErrorInputSchema = emptyInputSchema;
export const proposeSqlEditInputSchema = z.object({
  sql: boundedText(MAX_SQL_BYTES, "sql"),
  rationale: boundedText(MAX_RATIONALE_BYTES, "rationale"),
}).strict();

const connectionIdInput = boundedText(MAX_CONNECTION_ID_BYTES, "connectionId")
  .describe("Connection id from listConnections. Omit to use the active connection.")
  .optional();

const tableIndexesInputSchema = z.object({
  connectionId: connectionIdInput,
  schema: boundedText(MAX_SQL_BYTES, "schema"),
  table: boundedText(MAX_SQL_BYTES, "table"),
}).strict();

const explainSqlInputSchema = z.object({
  connectionId: connectionIdInput,
  sql: boundedText(MAX_SQL_BYTES, "sql"),
}).strict();

export const executeSqlInputSchema = z.object({
  connectionId: boundedText(MAX_CONNECTION_ID_BYTES, "connectionId")
    .describe("Suggested connection id from listConnections. Omit to use the active connection; the user may pick another one when approving.")
    .optional(),
  sql: boundedText(MAX_SQL_BYTES, "sql"),
  limit: z.number().int().min(1).max(MCP_MAX_QUERY_LIMIT).optional(),
}).strict();
const schemaSummaryInputSchema = z.object({
  connectionId: connectionIdInput,
  schema: boundedText(MAX_SQL_BYTES, "schema").optional(),
  table: boundedText(MAX_SQL_BYTES, "table").optional(),
  offset: z.number().int().min(0).optional(),
  limit: z.number().int().min(1).max(100).optional(),
}).strict();

// Output schemas describe the documented fields so clients can rely on them. They are
// loose (extra fields allowed) because the desktop backend owns these payloads; executeSql
// stays strict because its shape is bounded and assembled by the backend for MCP only.
const connectionSummaryOutput = z.object({
  connectionId: z.string(),
  label: z.string(),
  dialect: z.string(),
  mcpAccess: z.enum(["read", "write"]),
  environment: z.object({ id: z.string(), name: z.string() }).loose().optional(),
}).loose();
const getActiveSqlOutputSchema = z.object({
  sql: z.string(),
  dialect: z.string().nullable().describe("Dialect of the active tab's connection; null when it has no connection."),
}).loose();
const listConnectionsOutputSchema = z.object({
  activeConnectionId: z.string().nullable(),
  connections: z.array(connectionSummaryOutput),
}).loose();
const schemaSummaryOutputSchema = z.object({
  connectionId: z.string(),
  schemas: z.array(z.object({
    name: z.string(),
    relations: z.array(z.object({
      name: z.string(),
      kind: z.enum(["table", "view"]),
      description: z.string().optional().describe("Catalog comment of the table or view."),
      columns: z.array(z.object({ name: z.string(), dataType: z.string(), description: z.string().optional().describe("Catalog comment of the column.") }).loose()),
    }).loose()),
  }).loose()),
  nextOffset: z.number().int().min(0).optional().describe("Pass as offset to read the next page; absent on the last page."),
}).loose();
const tableIndexesOutputSchema = z.object({
  connectionId: z.string(),
  indexes: z.array(z.object({
    name: z.string(),
    unique: z.boolean(),
    primary: z.boolean(),
    columns: z.array(z.string()),
  }).loose()),
}).loose();
const explainSqlOutputSchema = z.object({
  connectionId: z.string(),
  textual: z.string(),
  format: z.enum(["text", "json", "xml", "dot"]),
}).loose();
const latestSqlExecutionErrorOutputSchema = z.object({
  error: z.object({
    message: z.string(),
    code: z.string().optional(),
    position: z.object({ start: z.number(), end: z.number().optional() }).loose().optional()
      .describe("Character offsets into the SQL returned by getActiveSql."),
  }).loose().nullable(),
}).loose();
const proposeSqlEditOutputSchema = z.object({ approved: z.boolean() }).loose();
const executeSqlOutputSchema = z.object({
  connectionId: z.string(),
  columns: z.array(z.object({ name: z.string(), dataType: z.string(), nullable: z.boolean() })),
  rows: z.array(z.array(z.unknown())),
  rowsAffected: z.number().optional(),
  rowsMoreAvailable: z.boolean(),
  elapsedMs: z.number(),
  truncated: z.boolean(),
}).strict();

type ToolResult = {
  content: [{ type: "text"; text: string }];
  isError?: boolean;
  structuredContent?: Record<string, unknown>;
};

function resultText(value: unknown): string {
  if (typeof value === "string") return value;
  return JSON.stringify(value) ?? "null";
}

function errorText(error: unknown): string {
  if (error instanceof BackendClientError) {
    return JSON.stringify({ code: error.code, message: error.message });
  }
  if (error instanceof z.ZodError) {
    return JSON.stringify({ code: "invalid_request", message: "invalid tool input" });
  }
  return JSON.stringify({ code: "backend_error", message: "MCP backend request failed" });
}

function success(value: unknown): ToolResult {
  return { content: [{ type: "text", text: resultText(value) }], ...(value !== null && typeof value === "object" && !Array.isArray(value) ? { structuredContent: value as Record<string, unknown> } : {}) };
}

function failure(error: unknown): ToolResult {
  return { content: [{ type: "text", text: errorText(error) }], isError: true };
}

async function invoke<T>(operation: () => Promise<T>): Promise<ToolResult> {
  try {
    return success(await operation());
  } catch (error) {
    return failure(error);
  }
}

/** Forwards an approved tool call; BackendMcpClient is the desktop implementation. */
export interface McpToolBackend {
  call<T>(tool: McpToolName, args: Record<string, unknown>, signal?: AbortSignal): Promise<T>;
}

export const DESKTOP_UNAVAILABLE_MESSAGE =
  "omni-sql desktop is not running: this MCP server was started in standalone mode without a runtime descriptor. "
  + "Start the omni-sql desktop app and launch the MCP server from it to use this tool.";

/**
 * Backend for standalone (introspection-only) mode. It has no endpoint, token or
 * database access: every tool call fails without leaving the process.
 */
export class DesktopUnavailableBackend implements McpToolBackend {
  call<T>(): Promise<T> {
    return Promise.reject(new BackendClientError({ code: "unavailable", message: DESKTOP_UNAVAILABLE_MESSAGE }));
  }
}

export interface CreateMcpServerOptions {
  /** Skill catalog served through the MCP Skills extension; omitted means no skills. */
  skills?: SkillCatalog;
}

const READ_ONLY = { readOnlyHint: true, destructiveHint: false, openWorldHint: false } as const;

export function createMcpServer(client: McpToolBackend, options: CreateMcpServerOptions = {}): McpServer {
  const server = new McpServer({
    name: "omni-sql",
    title: "omni-sql",
    version: MCP_SERVER_VERSION,
    description: "Local omni-sql desktop SQL IDE: schema, plans and approved SQL execution.",
  }, {
    instructions: MCP_SERVER_INSTRUCTIONS,
    cacheHints: {
      "tools/list": { ttlMs: LIST_CACHE_TTL_MS, cacheScope: "private" },
      "server/discover": { ttlMs: LIST_CACHE_TTL_MS, cacheScope: "private" },
    },
  });

  server.registerTool(
    "getActiveSql",
    {
      title: "Read active SQL",
      description: "Read SQL from active Omni SQL tab.",
      inputSchema: emptyInputSchema,
      outputSchema: getActiveSqlOutputSchema,
      annotations: READ_ONLY,
    },
    async (input, ctx) => invoke(() => {
      emptyInputSchema.parse(input);
      return client.call("getActiveSql", {}, ctx.mcpReq.signal);
    }),
  );

  server.registerTool(
    "getActiveConnectionContext",
    {
      title: "Read active connection",
      description: "Read safe context for the active Omni SQL connection: id, label, dialect, MCP access level and environment (e.g. development, staging, production).",
      inputSchema: emptyInputSchema,
      outputSchema: connectionSummaryOutput,
      annotations: READ_ONLY,
    },
    async (input, ctx) => invoke(() => {
      emptyInputSchema.parse(input);
      return client.call("getActiveConnectionContext", {}, ctx.mcpReq.signal);
    }),
  );

  server.registerTool(
    "listConnections",
    {
      title: "List connections",
      description: "List Omni SQL connections available to MCP with id, label, dialect, MCP access level and environment, plus the active connection id. Pass a connectionId to the other tools to work on a connection other than the active one; check the environment before targeting production.",
      inputSchema: emptyInputSchema,
      outputSchema: listConnectionsOutputSchema,
      annotations: READ_ONLY,
    },
    async (input, ctx) => invoke(() => {
      emptyInputSchema.parse(input);
      return client.call("listConnections", {}, ctx.mcpReq.signal);
    }),
  );

  server.registerTool(
    "getSchemaSummary",
    {
      title: "Read schema summary",
      description: "Read schema summary for a connection (the active one unless connectionId is given): tables and views with column names, types and catalog comments when the database has them. Use schema/table filters and offset/limit to page large databases.",
      inputSchema: schemaSummaryInputSchema,
      outputSchema: schemaSummaryOutputSchema,
      annotations: READ_ONLY,
    },
    async (input, ctx) => invoke(() => client.call("getSchemaSummary", schemaSummaryInputSchema.parse(input), ctx.mcpReq.signal)),
  );

  server.registerTool(
    "getTableIndexes",
    {
      title: "Read table indexes",
      description: "Read indexes for a table in an Omni SQL connection (the active one unless connectionId is given). Both schema and table are required; use getSchemaSummary to find them. A table without indexes returns an empty list.",
      inputSchema: tableIndexesInputSchema,
      outputSchema: tableIndexesOutputSchema,
      annotations: READ_ONLY,
    },
    async (input, ctx) => invoke(() => client.call("getTableIndexes", tableIndexesInputSchema.parse(input), ctx.mcpReq.signal)),
  );

  server.registerTool(
    "explainSql",
    {
      title: "Explain SQL",
      description: "Generate a non-executing query plan on an Omni SQL connection (the active one unless connectionId is given).",
      inputSchema: explainSqlInputSchema,
      outputSchema: explainSqlOutputSchema,
      annotations: READ_ONLY,
    },
    async (input, ctx) => invoke(() => client.call("explainSql", explainSqlInputSchema.parse(input), ctx.mcpReq.signal)),
  );

  server.registerTool(
    "getLatestSqlExecutionError",
    {
      title: "Read latest SQL error",
      description: "Read latest failed SQL execution error from active Omni SQL tab.",
      inputSchema: getLatestSqlExecutionErrorInputSchema,
      outputSchema: latestSqlExecutionErrorOutputSchema,
      annotations: READ_ONLY,
    },
    async (input, ctx) => invoke(() => {
      getLatestSqlExecutionErrorInputSchema.parse(input);
      return client.call("getLatestSqlExecutionError", {}, ctx.mcpReq.signal);
    }),
  );

  server.registerTool(
    "proposeSqlEdit",
    {
      title: "Propose SQL edit",
      description: "Propose SQL edit for explicit UI approval; never applies it automatically.",
      inputSchema: proposeSqlEditInputSchema,
      outputSchema: proposeSqlEditOutputSchema,
      annotations: { readOnlyHint: false, destructiveHint: false, idempotentHint: false, openWorldHint: false },
    },
    async (input, ctx) => invoke(() => client.call("proposeSqlEdit", proposeSqlEditInputSchema.parse(input), ctx.mcpReq.signal)),
  );

  server.registerTool("executeSql", {
    title: "Execute SQL (requires approval)",
    description: `Execute SQL after explicit approval in the desktop. Runs on the active connection unless connectionId suggests another one; the user can change the connection when approving, and the result's connectionId is the one actually used. Defaults to ${MCP_DEFAULT_QUERY_LIMIT} rows, at most ${MCP_MAX_QUERY_LIMIT}. Results are also byte-limited. May modify data or schema.`,
    inputSchema: executeSqlInputSchema,
    outputSchema: executeSqlOutputSchema,
    annotations: { readOnlyHint: false, destructiveHint: true, idempotentHint: false, openWorldHint: false },
  }, async (input, ctx) => invoke(() => client.call("executeSql", executeSqlInputSchema.parse(input), ctx.mcpReq.signal)));

  options.skills?.attach(server);
  return server;
}

/** Builds a server with the bundled skills; transports call it once per connection or request. */
async function createServerWithSkills(client: McpToolBackend): Promise<McpServer> {
  return createMcpServer(client, { skills: await loadOmniSqlSkills() });
}

/**
 * Serves the tools over STDIO for 2026-07-28 clients and 2025-era clients alike.
 * `transport` replaces process stdin/stdout (tests and embedding).
 */
export function startMcpServer(
  descriptor: RuntimeDescriptor,
  transport?: Transport,
): StdioServerHandle {
  const client = new BackendMcpClient(descriptor);
  return serveStdio(() => createServerWithSkills(client), transport ? { transport } : {});
}

/** Serves the same tools and schemas over STDIO, but every call reports that the desktop is not running. */
export function startStandaloneMcpServer(transport?: Transport): StdioServerHandle {
  const client = new DesktopUnavailableBackend();
  return serveStdio(() => createServerWithSkills(client), transport ? { transport } : {});
}

type HttpServerState = {
  activeRequests: number;
  maxConcurrentRequests: number;
  handler: McpHttpHandler;
  nodeHandler: NodeMcpRequestHandler;
};

class HttpRequestError extends Error {
  readonly status: number;

  constructor(
    status: number,
    message: string,
  ) {
    super(message);
    this.status = status;
  }
}

function writeHttpError(response: ServerResponse, status: number, message: string): void {
  if (response.headersSent) return;
  response.writeHead(status, {
    "content-type": "application/json",
    ...(status === 401 ? { "www-authenticate": "Bearer" } : {}),
    ...(status === 429 ? { "retry-after": "1" } : {}),
  });
  response.end(JSON.stringify({
    jsonrpc: "2.0",
    // -32700 is reserved for unparseable JSON; transport rejections use the server range.
    error: { code: status === 400 && message === "invalid JSON" ? -32700 : -32000, message },
    id: null,
  }));
}

function headerValue(value: string | string[] | undefined): string | undefined {
  return typeof value === "string" ? value : undefined;
}

function hasHttpAuthorization(request: IncomingMessage, authToken: string | undefined): boolean {
  if (!authToken) return false;
  const supplied = Buffer.from(headerValue(request.headers.authorization) ?? "");
  const expected = Buffer.from(`Bearer ${authToken}`);
  return supplied.length === expected.length && timingSafeEqual(supplied, expected);
}

function isValidHostHeader(value: string): boolean {
  if (!value || value !== value.trim() || /[,/\\?#@]/u.test(value)) return false;
  try {
    const parsed = new URL(`http://${value}`);
    return parsed.hostname.length > 0
      && parsed.pathname === "/"
      && parsed.search === ""
      && parsed.hash === "";
  } catch {
    return false;
  }
}

function isValidOrigin(value: string): boolean {
  if (value === "null") return false;
  try {
    const parsed = new URL(value);
    return (parsed.protocol === "http:" || parsed.protocol === "https:")
      && !parsed.username
      && !parsed.password
      && parsed.pathname === "/"
      && parsed.search === ""
      && parsed.hash === "";
  } catch {
    return false;
  }
}

function validateIngressHeaders(request: IncomingMessage): void {
  const host = request.headers.host;
  if (Array.isArray(host) || (host !== undefined && !isValidHostHeader(host))) {
    throw new HttpRequestError(400, "invalid host header");
  }
  const origin = request.headers.origin;
  if (Array.isArray(origin) || (origin !== undefined && !isValidOrigin(origin))) {
    throw new HttpRequestError(400, "invalid origin header");
  }
}

function parseIngressUrl(request: IncomingMessage): URL {
  const rawUrl = request.url;
  if (!rawUrl || !rawUrl.startsWith("/") || rawUrl.startsWith("//") || rawUrl.includes("#")) {
    throw new HttpRequestError(400, "invalid request URL");
  }
  const queryIndex = rawUrl.indexOf("?");
  const rawPath = queryIndex < 0 ? rawUrl : rawUrl.slice(0, queryIndex);
  if (rawPath !== MCP_HTTP_PATH) {
    throw new HttpRequestError(404, "not found");
  }
  try {
    const parsed = new URL(rawUrl, "http://127.0.0.1");
    if (parsed.pathname !== MCP_HTTP_PATH) throw new Error("path mismatch");
    return parsed;
  } catch {
    throw new HttpRequestError(400, "invalid request URL");
  }
}

async function readJsonBody(request: IncomingMessage): Promise<unknown> {
  const rawContentLength = request.headers["content-length"];
  if (Array.isArray(rawContentLength)) {
    throw new HttpRequestError(400, "invalid content length");
  }
  const contentLength = rawContentLength;
  if (contentLength !== undefined) {
    const declared = Number(contentLength);
    if (!/^\d+$/.test(contentLength) || !Number.isSafeInteger(declared) || declared < 0) {
      throw new HttpRequestError(400, "invalid content length");
    }
    if (declared > MAX_REQUEST_BYTES) {
      request.resume();
      throw new HttpRequestError(413, "request is too large");
    }
  }

  const chunks: Buffer[] = [];
  let totalBytes = 0;
  for await (const chunk of request) {
    const buffer = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
    totalBytes += buffer.byteLength;
    if (totalBytes > MAX_REQUEST_BYTES) {
      request.resume();
      throw new HttpRequestError(413, "request is too large");
    }
    chunks.push(buffer);
  }

  const raw = Buffer.concat(chunks, totalBytes).toString("utf8");
  if (!raw) return undefined;
  try {
    return JSON.parse(raw) as unknown;
  } catch {
    throw new HttpRequestError(400, "invalid JSON");
  }
}

function httpOptions(options: StreamableHttpServerOptions): {
  httpToken: string;
  maxConcurrentRequests: number;
} {
  const httpToken = options.httpToken ?? options.authToken;
  if (typeof httpToken !== "string" || !httpToken || httpToken.length > MAX_TOKEN_LENGTH) {
    throw new Error("MCP HTTP token must be configured with OMNI_SQL_MCP_HTTP_TOKEN");
  }
  const maxConcurrentRequests = options.maxConcurrentRequests ?? DEFAULT_MCP_HTTP_MAX_CONCURRENT_REQUESTS;
  if (!Number.isSafeInteger(maxConcurrentRequests) || maxConcurrentRequests < 1) {
    throw new Error("MCP HTTP max concurrent requests must be a positive integer");
  }
  return { httpToken, maxConcurrentRequests };
}

async function handleStreamableHttpRequest(
  request: IncomingMessage,
  response: ServerResponse,
  state: HttpServerState,
  options: StreamableHttpServerOptions,
): Promise<void> {
  try {
    parseIngressUrl(request);
    validateIngressHeaders(request);
    if (options.allowedHosts && !options.allowedHosts.map((host) => host.endsWith(":0") ? `${host.slice(0, -1)}${request.socket.localPort}` : host).includes(headerValue(request.headers.host) ?? "")) {
      throw new HttpRequestError(403, "host not allowed");
    }
    const origin = headerValue(request.headers.origin);
    if (origin && options.allowedOrigins && !options.allowedOrigins.includes(origin)) {
      throw new HttpRequestError(403, "origin not allowed");
    }
  } catch (error) {
    request.resume();
    if (error instanceof HttpRequestError) {
      writeHttpError(response, error.status, error.message);
      return;
    }
    throw error;
  }
  if (!hasHttpAuthorization(request, options.authToken)) {
    request.resume();
    writeHttpError(response, 401, "unauthorized");
    return;
  }
  // The endpoint is stateless (2026-07-28 and stateless 2025 serving): every exchange is a
  // POST; there are no sessions to resume with GET or to end with DELETE.
  if (request.method !== "POST") {
    request.resume();
    response.writeHead(405, { allow: "POST" });
    response.end();
    return;
  }
  if (state.activeRequests >= state.maxConcurrentRequests) {
    request.resume();
    writeHttpError(response, 429, "MCP request capacity reached; retry shortly");
    return;
  }

  state.activeRequests += 1;
  try {
    let parsedBody: unknown;
    try {
      parsedBody = await readJsonBody(request);
    } catch (error) {
      if (error instanceof HttpRequestError) {
        writeHttpError(response, error.status, error.message);
        return;
      }
      throw error;
    }
    await state.nodeHandler(request, response, parsedBody);
  } finally {
    state.activeRequests -= 1;
  }
}

const serverRequestCounts = new WeakMap<HttpServer, () => number>();
/** MCP requests the HTTP endpoint is serving right now (tool calls awaiting approval included). */
export function getHttpActiveRequestCount(server: HttpServer): number { return serverRequestCounts.get(server)?.() ?? 0; }

const serverHandlers = new WeakMap<HttpServer, McpHttpHandler>();
const serverClosePromises = new WeakMap<HttpServer, Promise<void>>();

function validateHttpPort(port: number): void {
  if (!Number.isSafeInteger(port) || port < 0 || port > 65_535) {
    throw new Error("MCP HTTP port must be an integer from 0 to 65535");
  }
}

function closeHttpListener(server: HttpServer): Promise<void> {
  if (!server.listening) return Promise.resolve();
  server.closeAllConnections();
  return new Promise((resolve, reject) => {
    server.close((error) => error ? reject(error) : resolve());
  });
}

export function createStreamableHttpServer(
  client: McpToolBackend,
  options: StreamableHttpServerOptions = {},
): HttpServer {
  requireLoopbackHost(options.host ?? DEFAULT_MCP_HTTP_HOST);
  validateHttpPort(options.port ?? DEFAULT_MCP_HTTP_PORT);
  const { httpToken, maxConcurrentRequests } = httpOptions(options);
  // A fresh McpServer answers each request: no per-client state lives in this process.
  const handler = createMcpHandler(() => createServerWithSkills(client), { maxRequestBodySize: MAX_REQUEST_BYTES });
  const state: HttpServerState = {
    activeRequests: 0,
    maxConcurrentRequests,
    handler,
    nodeHandler: toNodeHandler(handler, { maxRequestBodySize: MAX_REQUEST_BYTES }),
  };
  const server = createServer((request, response) => {
    handleStreamableHttpRequest(request, response, state, { ...options, authToken: httpToken }).catch(() => {
      writeHttpError(response, 500, "MCP request failed");
    });
  });
  serverRequestCounts.set(server, () => state.activeRequests);
  serverHandlers.set(server, handler);
  server.once("close", () => {
    void handler.close().catch(() => undefined);
  });
  return server;
}

export async function closeStreamableHttpServer(server: HttpServer): Promise<void> {
  const existing = serverClosePromises.get(server);
  if (existing) return existing;
  const closing = (async () => {
    await serverHandlers.get(server)?.close().catch(() => undefined);
    await closeHttpListener(server);
  })();
  serverClosePromises.set(server, closing);
  await closing;
}

function listen(server: HttpServer, host: string, port: number): Promise<void> {
  return new Promise((resolve, reject) => {
    const onError = (error: Error) => reject(error);
    server.once("error", onError);
    server.listen(port, host, () => {
      server.off("error", onError);
      resolve();
    });
  });
}

export async function startMcpHttpServer(
  descriptor: RuntimeDescriptor,
  options: StreamableHttpServerOptions = {},
): Promise<HttpServer> {
  const host = options.host ?? DEFAULT_MCP_HTTP_HOST;
  const port = options.port ?? DEFAULT_MCP_HTTP_PORT;
  requireLoopbackHost(host);
  validateHttpPort(port);
  const httpToken = options.httpToken ?? options.authToken;
  if (!httpToken) throw new Error("MCP HTTP token must be configured with OMNI_SQL_MCP_HTTP_TOKEN");
  const server = createStreamableHttpServer(new BackendMcpClient(descriptor), { ...options, httpToken });
  try {
    await listen(server, host, port);
  } catch (error) {
    await closeStreamableHttpServer(server).catch(() => undefined);
    throw error;
  }
  return server;
}

function parseTransportMode(value: string | undefined): McpTransportMode {
  switch (value) {
    case undefined:
    case "stdio":
      return "stdio";
    case "http":
    case "streamable-http":
      return "streamable-http";
    default:
      throw new Error("MCP transport must be stdio or streamable-http");
  }
}

function parsePort(value: string | undefined): number {
  if (value === undefined) return DEFAULT_MCP_HTTP_PORT;
  if (!/^\d+$/.test(value)) throw new Error("MCP HTTP port must be an integer from 0 to 65535");
  const port = Number(value);
  if (!Number.isSafeInteger(port) || port > 65_535) {
    throw new Error("MCP HTTP port must be an integer from 0 to 65535");
  }
  return port;
}

export interface McpCliOptions {
  descriptorPath: string;
  transport: McpTransportMode;
  httpHost: string;
  httpPort: number;
  httpToken?: string;
}

/** Introspection-only mode: no descriptor, STDIO only, every tool call fails. */
export interface McpStandaloneCliOptions {
  standalone: true;
  transport: "stdio";
}

/** Parses desktop-mode options; standalone mode is rejected here (see parseMcpCliMode). */
export function parseMcpCliOptions(argv: string[], env: NodeJS.ProcessEnv): McpCliOptions {
  const options = parseMcpCliMode(argv, env);
  if ("standalone" in options) throw new Error("standalone mode has no runtime descriptor options");
  return options;
}

export function parseMcpCliMode(
  argv: string[],
  env: NodeJS.ProcessEnv,
): McpCliOptions | McpStandaloneCliOptions {
  let descriptorPath: string | undefined;
  let standalone = false;
  let explicitTransport: string | undefined;
  let explicitHost: string | undefined;
  let explicitPort: string | undefined;

  for (let index = 0; index < argv.length; index += 1) {
    const argument = argv[index];
    if (argument === undefined) throw new Error("usage: node dist/index.js [runtime-descriptor-path] [options]");
    if (argument === "--standalone") {
      standalone = true;
      continue;
    }
    if (argument === "--streamable-http" || argument === "--http") {
      explicitTransport = "streamable-http";
      continue;
    }
    if (argument === "--transport" || argument === "--http-transport") {
      const value = argv[index + 1];
      if (value === undefined) throw new Error("usage: node dist/index.js [runtime-descriptor-path] [options]");
      explicitTransport = value;
      index += 1;
      continue;
    }
    if (argument.startsWith("--transport=") || argument.startsWith("--http-transport=")) {
      explicitTransport = argument.slice(argument.indexOf("=") + 1);
      continue;
    }
    if (argument === "--host" || argument === "--http-host") {
      const value = argv[index + 1];
      if (value === undefined) throw new Error("usage: node dist/index.js [runtime-descriptor-path] [options]");
      explicitHost = value;
      index += 1;
      continue;
    }
    if (argument.startsWith("--host=") || argument.startsWith("--http-host=")) {
      explicitHost = argument.slice(argument.indexOf("=") + 1);
      continue;
    }
    if (argument === "--port" || argument === "--http-port") {
      const value = argv[index + 1];
      if (value === undefined) throw new Error("usage: node dist/index.js [runtime-descriptor-path] [options]");
      explicitPort = value;
      index += 1;
      continue;
    }
    if (argument.startsWith("--port=") || argument.startsWith("--http-port=")) {
      explicitPort = argument.slice(argument.indexOf("=") + 1);
      continue;
    }
    if (argument.startsWith("-")) {
      throw new Error("usage: node dist/index.js [runtime-descriptor-path] [options]");
    }
    if (descriptorPath !== undefined) {
      throw new Error("usage: node dist/index.js [runtime-descriptor-path] [options]");
    }
    descriptorPath = argument;
  }

  if (standalone || env.OMNI_SQL_MCP_STANDALONE === "1") {
    if (descriptorPath !== undefined || env.OMNI_SQL_MCP_DESCRIPTOR) {
      throw new Error("standalone mode does not accept a runtime descriptor");
    }
    if (explicitTransport !== undefined || explicitHost !== undefined || explicitPort !== undefined
      || parseTransportMode(env.OMNI_SQL_MCP_TRANSPORT) !== "stdio") {
      throw new Error("standalone mode supports only the stdio transport");
    }
    return { standalone: true, transport: "stdio" };
  }
  const resolvedDescriptorPath = descriptorPath ?? env.OMNI_SQL_MCP_DESCRIPTOR;
  if (!resolvedDescriptorPath) throw new Error("runtime descriptor path is required");
  const transport = parseTransportMode(explicitTransport ?? env.OMNI_SQL_MCP_TRANSPORT);
  const httpHost = explicitHost ?? env.OMNI_SQL_MCP_HTTP_HOST ?? DEFAULT_MCP_HTTP_HOST;
  requireLoopbackHost(httpHost);
  const httpToken = transport === "streamable-http"
    ? env.OMNI_SQL_MCP_HTTP_TOKEN
    : undefined;
  if (transport === "streamable-http" && (!httpToken || httpToken.length > MAX_TOKEN_LENGTH)) {
    throw new Error("MCP HTTP token must be configured by OMNI_SQL_MCP_HTTP_TOKEN");
  }
  return {
    descriptorPath: resolvedDescriptorPath,
    transport,
    httpHost,
    httpPort: transport === "streamable-http"
      ? parsePort(explicitPort ?? env.OMNI_SQL_MCP_HTTP_PORT)
      : DEFAULT_MCP_HTTP_PORT,
    ...(httpToken ? { httpToken } : {}),
  };
}

export function diagnostic(error: unknown): string {
  const message = error instanceof Error ? error.message : "startup failed";
  return [...message]
    .map((character) => {
      const code = character.charCodeAt(0);
      return code <= 0x1f || code === 0x7f ? " " : character;
    })
    .join("");
}

export async function main(argv = process.argv.slice(2), env = process.env): Promise<void> {
  const options = parseMcpCliMode(argv, env);
  if ("standalone" in options) {
    process.stderr.write("[omni-sql-mcp] standalone mode: tools are listed, but every call fails until the desktop app starts the server\n");
    startStandaloneMcpServer();
    return;
  }
  const descriptor = await readRuntimeDescriptor(options.descriptorPath);
  if (options.transport === "stdio") {
    startMcpServer(descriptor);
    return;
  }
  const server = await startMcpHttpServer(descriptor, {
    host: options.httpHost,
    port: options.httpPort,
    httpToken: options.httpToken,
  });
  let shutdownPromise: Promise<void> | undefined;
  const shutdown = (): void => {
    shutdownPromise ??= closeStreamableHttpServer(server).catch((error: unknown) => {
      process.stderr.write(`[omni-sql-mcp] ${diagnostic(error)}\n`);
    }).finally(() => {
      process.off("SIGINT", shutdown);
      process.off("SIGTERM", shutdown);
    });
  };
  process.once("SIGINT", shutdown);
  process.once("SIGTERM", shutdown);
  const address = server.address();
  if (address && typeof address !== "string") {
    process.stderr.write(`[omni-sql-mcp] Streamable HTTP listening at http://${address.address}:${address.port}${MCP_HTTP_PATH}\n`);
  }
}
