---
name: safe-execution
description: Run SQL through omni-sql's executeSql safely. Use before executing any statement on a user's database, especially writes, DDL or anything on a production connection.
---

# Safe SQL execution with omni-sql

executeSql never runs on its own: the user approves every call in the omni-sql desktop and may
pick a different connection. Make that decision easy and safe.

1. Call `listConnections` (or `getActiveConnectionContext`) and read the target connection's
   `environment` and `mcpAccess`.
   - `environment.id` of `production` (or a custom name that sounds like it): be conservative.
     State the target explicitly and prefer read-only statements.
   - `mcpAccess` of `read`: the desktop rejects statements that write, lock rows or change the
     session. Do not try to work around it.
2. Check names before writing SQL: use `getSchemaSummary` with `schema`/`table` filters instead of
   guessing tables or columns.
3. For non-trivial SELECTs, call `explainSql` first. It never executes the statement.
4. Always pass a small `limit` when you only need a sample (the default is 100 rows). Read
   `rowsMoreAvailable` and `truncated` before concluding that a result is complete.
5. For INSERT, UPDATE, DELETE, MERGE or DDL:
   - Tell the user in plain words what will change and roughly how many rows, before calling.
   - Prefer a preceding `SELECT COUNT(*)` with the same WHERE clause.
   - Never send an UPDATE or DELETE without a WHERE clause unless the user asked for exactly that.
   - Send one statement per call so the user approves each change separately.
6. If the user only wants SQL in their editor, use `proposeSqlEdit` instead: it never executes.
7. If the result's `connectionId` differs from the one you suggested, the user switched connections
   while approving. Report results against the connection that was actually used.
