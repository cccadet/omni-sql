import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import type { QueryBatch } from "@omni-sql/adapters-core";
import { sqlLiteral, validateDumpParams, writeDump, type DumpSource } from "./dump.ts";

function source(rows: Record<string, unknown[][]>, failOn?: string): DumpSource {
  return {
    dialect: "postgres",
    tableDefinition: async (schema, table) => `CREATE TABLE "${schema}"."${table}" (id integer, name text)`,
    async *rows(sql): AsyncIterable<QueryBatch> {
      const table = /"([^"]+)"$/u.exec(sql)?.[1] ?? "";
      if (table === failOn) throw new Error("connection lost");
      const all = rows[table] ?? [];
      for (let index = 0; index < all.length; index += 2) {
        yield { columns: [{ name: "id", dataType: "int4", nullable: false }, { name: "name", dataType: "text", nullable: true }], rows: all.slice(index, index + 2) };
      }
    },
  };
}

function tempPath(): string {
  return path.join(fs.mkdtempSync(path.join(os.tmpdir(), "omni-dump-")), "out.sql");
}

test("dump writes structure and INSERTs that quote values, and honours the row limit", async () => {
  const file = tempPath();
  const result = await writeDump(source({ users: [[1, "O'Brien"], [2, null], [3, "c"]], empty: [] }), {
    connectionId: "c", schema: "public", tables: ["users", "empty"], includeStructure: true, includeData: true, rowLimit: 2, path: file,
  }, new AbortController().signal);
  const text = fs.readFileSync(file, "utf8");
  assert.deepEqual(result, { path: file, tables: 2, rows: 2, truncatedTables: ["users"] });
  assert.match(text, /CREATE TABLE "public"\."users" \(id integer, name text\);/u);
  assert.match(text, /INSERT INTO "public"\."users" \("id", "name"\) VALUES\n {2}\(1, 'O''Brien'\),\n {2}\(2, NULL\);/u);
  assert.doesNotMatch(text, /'c'/u);
  assert.match(text, /CREATE TABLE "public"\."empty"/u);
  assert.equal(fs.existsSync(`${file}.part`), false);
});

test("a failed dump leaves neither the file nor its partial copy", async () => {
  const file = tempPath();
  await assert.rejects(writeDump(source({ a: [[1, "x"]] }, "b"), {
    connectionId: "c", schema: "s", tables: ["a", "b"], includeStructure: false, includeData: true, path: file,
  }, new AbortController().signal), /connection lost/u);
  assert.equal(fs.existsSync(file), false);
  assert.equal(fs.existsSync(`${file}.part`), false);
});

test("dump literals follow each dialect", () => {
  assert.equal(sqlLiteral(true, "postgres"), "TRUE");
  assert.equal(sqlLiteral(true, "sqlserver"), "1");
  assert.equal(sqlLiteral("a\\b", "mysql"), "'a\\\\b'");
  assert.equal(sqlLiteral("é", "sqlserver"), "N'é'");
  assert.equal(sqlLiteral(new Uint8Array([1, 255]), "postgres"), "'\\x01ff'::bytea");
  assert.equal(sqlLiteral(new Uint8Array([1, 255]), "oracle"), "HEXTORAW('01ff')");
  assert.equal(sqlLiteral(new Date(Date.UTC(2024, 0, 2, 3, 4, 5, 6)), "oracle"), "'2024-01-02 03:04:05.006'");
  assert.equal(sqlLiteral({ a: 1 }, "postgres"), `'{"a":1}'`);
});

test("dump parameters must name a .sql file and some content", () => {
  const base = { connectionId: "c", schema: "s", tables: ["t"], includeStructure: true, includeData: false, path: path.resolve("x.sql") };
  assert.doesNotThrow(() => validateDumpParams(base));
  assert.throws(() => validateDumpParams({ ...base, path: "relative.sql" }));
  assert.throws(() => validateDumpParams({ ...base, path: path.resolve("x.txt") }));
  assert.throws(() => validateDumpParams({ ...base, includeStructure: false }));
  assert.throws(() => validateDumpParams({ ...base, tables: [] }));
});
