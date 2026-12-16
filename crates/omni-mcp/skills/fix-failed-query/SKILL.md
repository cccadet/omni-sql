---
name: fix-failed-query
description: Diagnose and fix the SQL that just failed in the user's active omni-sql tab, then propose the corrected SQL in their editor for approval.
---

# Fix the query that failed in omni-sql

1. Call `getLatestSqlExecutionError`. If `error` is null, nothing failed recently: ask the user what
   is wrong instead of guessing.
2. Call `getActiveSql` to read the statement and its `dialect`. When `error.position` is present it is
   a character offset into that SQL: look there first.
3. Confirm identifiers with `getSchemaSummary` filtered by `schema`/`table`. Unknown column and
   relation errors are usually typos, wrong schema qualification or case-sensitive quoting
   (PostgreSQL and Oracle fold unquoted names differently).
4. Apply dialect rules for the fix: for example `LIMIT` vs `TOP` vs `FETCH FIRST`, string
   concatenation (`||` vs `+` vs `CONCAT`), identifier quoting (`"x"`, `[x]`, `\`x\``) and date
   functions.
5. Use `explainSql` on the corrected statement to validate it without executing it.
6. Call `proposeSqlEdit` with the full corrected SQL and a short rationale naming the cause. The user
   accepts or rejects it in the desktop; do not call executeSql unless the user asks you to run it.
