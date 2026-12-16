---
name: explore-schema
description: Explore a database's structure through omni-sql without overloading context, paging through schemas, tables, columns and indexes.
---

# Explore a database schema with omni-sql

1. `listConnections` shows every connection available to MCP with its dialect and environment. Pass a
   `connectionId` to the other tools to work on a connection other than the active one.
2. `getSchemaSummary` returns schemas, relations (tables and views) and columns. On large databases:
   - Filter with `schema` and, when you know it, `table`.
   - Page with `limit` (at most 100) and `offset`. Continue with `nextOffset` while it is present;
     stop as soon as you have what the task needs.
3. `getTableIndexes` lists a table's indexes (unique, primary and column order). It is the closest
   thing to keys and constraints the tools expose; infer foreign keys from naming only as a hint and
   say so.
4. To look at data, follow the safe-execution skill: a SELECT with a small `limit` through executeSql,
   which the user approves in the desktop.
5. Summarize what you found (main tables, how they relate, naming conventions) instead of dumping
   raw schema listings back to the user.
