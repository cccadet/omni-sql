---
name: optimize-query
description: Analyze a slow query in omni-sql using its execution plan and the table indexes, and propose a faster version or index changes for the user to approve.
---

# Optimize a query with omni-sql

1. Get the statement: `getActiveSql`, or the SQL the user gave you.
2. Call `explainSql`. The plan's `format` depends on the dialect:
   - PostgreSQL: JSON (`EXPLAIN (FORMAT JSON)`). Look for Seq Scan on large tables, large row
     estimates, nested loops over many rows and sorts or hashes that spill.
   - SQL Server: showplan XML. Look for Table/Clustered Index Scan, Key Lookup, missing-index hints
     and implicit conversions.
   - MySQL/MariaDB and others: text. Look for full scans (`type: ALL`), "Using filesort" and
     "Using temporary".
3. For each relation that is scanned, call `getTableIndexes` and compare its indexes with the
   WHERE, JOIN and ORDER BY columns. Column order in composite indexes matters.
4. Prefer query rewrites first: sargable predicates (no functions on indexed columns), selecting
   only needed columns, replacing correlated subqueries with joins, and `EXISTS` instead of
   `IN` over large sets.
5. Propose the rewrite with `proposeSqlEdit` and explain the expected plan change.
6. Index creation is a schema change on the user's database. Suggest the `CREATE INDEX` statement and
   its trade-offs (write cost, size, locking) in your answer; run it with executeSql only if the user
   explicitly asks, following the safe-execution skill.
7. Re-run `explainSql` after a change to confirm the plan actually improved.
