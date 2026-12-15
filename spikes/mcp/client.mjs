/* global process, console, URL, fetch */
// Spike 3 client: run from packages/mcp-server so the TS SDK resolves:
//   Get-Content ../../spikes/mcp/client.mjs -Raw | node --input-type=module - <server-exe> <skills-dir> <port>
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { Client, StreamableHTTPClientTransport } from "@modelcontextprotocol/client";
import { SkillsClient } from "@modelcontextprotocol/client/ext/skills";
import { StdioClientTransport } from "@modelcontextprotocol/client/stdio";

const [exe, skillsDir, port] = process.argv.slice(2);
const token = "spike-token-123";
const expectedSkills = ["explore-schema", "fix-failed-query", "optimize-query", "safe-execution"].map((s) => `skill://omni-sql/${s}/SKILL.md`);

async function exercise(client, label) {
  const tools = (await client.listTools()).tools;
  assert.deepEqual(tools.map((t) => t.name), ["listConnections"]);
  assert.ok(tools[0].outputSchema, "output schema present");
  assert.equal(tools[0].annotations?.readOnlyHint, true);
  const call = await client.callTool({ name: "listConnections", arguments: {} });
  assert.equal(call.structuredContent.activeConnectionId, "conn-1");
  const skills = new SkillsClient(client);
  const { skills: entries } = await skills.list();
  assert.deepEqual(entries.map((e) => e.uri).sort(), expectedSkills);
  for (const entry of entries) {
    const file = await skills.read(entry); // verifies size + sha256 digest + frontmatter
    assert.ok(file.body.length > 200);
  }
  console.log(`${label}: protocol=${client.getNegotiatedProtocolVersion()} server=${JSON.stringify(client.getServerVersion())} instructions=${JSON.stringify(client.getInstructions())} tools+skills OK (${entries.length} skills read and verified)`);
}

// 1. stdio, 2025-era handshake (SDK default without negotiation) and modern.
for (const modern of [false, true]) {
  const client = new Client({ name: "spike", version: "1" }, modern ? { versionNegotiation: { mode: "auto" } } : {});
  await client.connect(new StdioClientTransport({ command: exe, args: [skillsDir] }));
  await exercise(client, `stdio ${modern ? "modern" : "2025-era"}`);
  await client.close();
}

// 2. Streamable HTTP with bearer auth.
const server = spawn(exe, [skillsDir, "--http", port, token], { stdio: ["ignore", "inherit", "pipe"] });
await new Promise((resolve) => server.stderr.once("data", resolve));
try {
  for (const modern of [false, true]) {
    const client = new Client({ name: "spike", version: "1" }, modern ? { versionNegotiation: { mode: "auto" } } : {});
    await client.connect(new StreamableHTTPClientTransport(new URL(`http://127.0.0.1:${port}/mcp`), {
      requestInit: { headers: { authorization: `Bearer ${token}` } },
    }));
    await exercise(client, `http ${modern ? "modern" : "2025-era"}`);
    await client.close();
  }
  const denied = await fetch(`http://127.0.0.1:${port}/mcp`, {
    method: "POST",
    headers: { authorization: "Bearer wrong", "content-type": "application/json", accept: "application/json, text/event-stream" },
    body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: "2025-03-26", capabilities: {}, clientInfo: { name: "x", version: "1" } } }),
  });
  assert.equal(denied.status, 401);
  console.log("http wrong token -> 401 OK");
} finally {
  server.kill();
}
