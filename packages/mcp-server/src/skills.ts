import { memorySkillFiles, SkillsExtension, type SkillCatalog } from "@modelcontextprotocol/server/ext/skills";

/**
 * Agent Skills served through the MCP Skills extension (`io.modelcontextprotocol/skills`).
 * They teach workflows that combine the omni-sql tools; clients load a skill's body only
 * when they use it. The skills are static text bundled with the server: they never carry
 * credentials, connection details or user data.
 */
export const OMNI_SQL_SKILL_FILES: Readonly<Record<string, string>> = {
  "safe-execution/SKILL.md": `---
name: safe-execution
description: Run SQL through omni-sql's executeSql safely. Use before executing any statement on a user's database, especially writes, DDL or anything on a production connection.
---

# Safe SQL execution with omni-sql

executeSql never runs on its own: the user approves every call in the omni-sql desktop and may
pick a different connection. Make that decision easy and safe.

1. Call \`listConnections\` (or \`getActiveConnectionContext\`) and read the target connection's
   \`environment\` and \`mcpAccess\`.
   - \`environment.id\` of \`production\` (or a custom name that sounds like it): be conservative.
     State the target explicitly and prefer read-only statements.
   - \`mcpAccess\` of \`read\`: the desktop rejects statements that write, lock rows or change the
     session. Do not try to work around it.
2. Check names before writing SQL: use \`getSchemaSummary\` with \`schema\`/\`table\` filters instead of
   guessing tables or columns.
3. For non-trivial SELECTs, call \`explainSql\` first. It never executes the statement.
4. Always pass a small \`limit\` when you only need a sample (the default is 100 rows). Read
   \`rowsMoreAvailable\` and \`truncated\` before concluding that a result is complete.
5. For INSERT, UPDATE, DELETE, MERGE or DDL:
   - Tell the user in plain words what will change and roughly how many rows, before calling.
   - Prefer a preceding \`SELECT COUNT(*)\` with the same WHERE clause.
   - Never send an UPDATE or DELETE without a WHERE clause unless the user asked for exactly that.
   - Send one statement per call so the user approves each change separately.
6. If the user only wants SQL in their editor, use \`proposeSqlEdit\` instead: it never executes.
7. If the result's \`connectionId\` differs from the one you suggested, the user switched connections
   while approving. Report results against the connection that was actually used.
`,
  "fix-failed-query/SKILL.md": `---
name: fix-failed-query
description: Diagnose and fix the SQL that just failed in the user's active omni-sql tab, then propose the corrected SQL in their editor for approval.
---

# Fix the query that failed in omni-sql

1. Call \`getLatestSqlExecutionError\`. If \`error\` is null, nothing failed recently: ask the user what
   is wrong instead of guessing.
2. Call \`getActiveSql\` to read the statement and its \`dialect\`. When \`error.position\` is present it is
   a character offset into that SQL: look there first.
3. Confirm identifiers with \`getSchemaSummary\` filtered by \`schema\`/\`table\`. Unknown column and
   relation errors are usually typos, wrong schema qualification or case-sensitive quoting
   (PostgreSQL and Oracle fold unquoted names differently).
4. Apply dialect rules for the fix: for example \`LIMIT\` vs \`TOP\` vs \`FETCH FIRST\`, string
   concatenation (\`||\` vs \`+\` vs \`CONCAT\`), identifier quoting (\`"x"\`, \`[x]\`, \`\\\`x\\\`\`) and date
   functions.
5. Use \`explainSql\` on the corrected statement to validate it without executing it.
6. Call \`proposeSqlEdit\` with the full corrected SQL and a short rationale naming the cause. The user
   accepts or rejects it in the desktop; do not call executeSql unless the user asks you to run it.
`,
  "optimize-query/SKILL.md": `---
name: optimize-query
description: Analyze a slow query in omni-sql using its execution plan and the table indexes, and propose a faster version or index changes for the user to approve.
---

# Optimize a query with omni-sql

1. Get the statement: \`getActiveSql\`, or the SQL the user gave you.
2. Call \`explainSql\`. The plan's \`format\` depends on the dialect:
   - PostgreSQL: JSON (\`EXPLAIN (FORMAT JSON)\`). Look for Seq Scan on large tables, large row
     estimates, nested loops over many rows and sorts or hashes that spill.
   - SQL Server: showplan XML. Look for Table/Clustered Index Scan, Key Lookup, missing-index hints
     and implicit conversions.
   - MySQL/MariaDB and others: text. Look for full scans (\`type: ALL\`), "Using filesort" and
     "Using temporary".
3. For each relation that is scanned, call \`getTableIndexes\` and compare its indexes with the
   WHERE, JOIN and ORDER BY columns. Column order in composite indexes matters.
4. Prefer query rewrites first: sargable predicates (no functions on indexed columns), selecting
   only needed columns, replacing correlated subqueries with joins, and \`EXISTS\` instead of
   \`IN\` over large sets.
5. Propose the rewrite with \`proposeSqlEdit\` and explain the expected plan change.
6. Index creation is a schema change on the user's database. Suggest the \`CREATE INDEX\` statement and
   its trade-offs (write cost, size, locking) in your answer; run it with executeSql only if the user
   explicitly asks, following the safe-execution skill.
7. Re-run \`explainSql\` after a change to confirm the plan actually improved.
`,
  "explore-schema/SKILL.md": `---
name: explore-schema
description: Explore a database's structure through omni-sql without overloading context, paging through schemas, tables, columns and indexes.
---

# Explore a database schema with omni-sql

1. \`listConnections\` shows every connection available to MCP with its dialect and environment. Pass a
   \`connectionId\` to the other tools to work on a connection other than the active one.
2. \`getSchemaSummary\` returns schemas, relations (tables and views) and columns. On large databases:
   - Filter with \`schema\` and, when you know it, \`table\`.
   - Page with \`limit\` (at most 100) and \`offset\`. Continue with \`nextOffset\` while it is present;
     stop as soon as you have what the task needs.
3. \`getTableIndexes\` lists a table's indexes (unique, primary and column order). It is the closest
   thing to keys and constraints the tools expose; infer foreign keys from naming only as a hint and
   say so.
4. To look at data, follow the safe-execution skill: a SELECT with a small \`limit\` through executeSql,
   which the user approves in the desktop.
5. Summarize what you found (main tables, how they relate, naming conventions) instead of dumping
   raw schema listings back to the user.
`,
};

const SKILL_CACHE_TTL_MS = 60 * 60 * 1_000;

let catalog: Promise<SkillCatalog> | undefined;

/** Loads the bundled skills once; every McpServer instance attaches the same catalog. */
export function loadOmniSqlSkills(): Promise<SkillCatalog> {
  catalog ??= SkillsExtension.load(memorySkillFiles({ ...OMNI_SQL_SKILL_FILES }), {
    prefix: "omni-sql",
    strict: true,
    cacheHint: { ttlMs: SKILL_CACHE_TTL_MS, cacheScope: "private" },
  });
  return catalog;
}
