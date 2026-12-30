---
name: local-analysis
description: Analyze CSV, Excel, Parquet or JSON files and query results with omni-sql's local DuckDB, and join data from different databases and files. Use when the user points to a data file, wants to cross a file with a database, or asks to continue, save or look up an earlier analysis.
---

# Analyze data in omni-sql's local DuckDB

The app has a DuckDB of its own (the connection with dialect `duckdb`). Data copied there stays on the
user's computer, shows up in the sidebar of their app, and can be joined with SQL. Do the work there:
bring small answers into the conversation, not raw rows.

An **analysis** groups what answers one question, such as "Sales 2026": its datasets and its saved
queries. The user opens it in a tab of its own, and it is the history you can consult later.

1. **Look for an earlier analysis.** `listAnalyses` with a word of the subject in `search`. If one
   fits, `getAnalysis` returns its notes, datasets and SQL: continue from there instead of starting
   over. `copiedAt` says how old each copy is; when that matters, ask the user to press Refresh in
   the analysis, which reads the source again and keeps the table's name. `getSchemaSummary` on the
   `duckdb` connection also lists datasets that are in no analysis.
2. **Create the analysis** when none fits and the work is worth keeping: `saveAnalysis` with a short
   title the user will recognize and, in `notes`, the question. It asks for no approval. One question,
   one analysis; a single quick lookup needs none.
3. **Bring the data in.** Each import waits for the user's approval. Pass `analysisId` so that the
   dataset goes into the analysis.
   - A file: `importFile` with its absolute path. For Excel, name the `sheet`; when titles or notes
     sit above the table, pass a `range` such as `A4:F500`. An unknown sheet fails with the names
     that exist.
   - A database: `importQueryResult` with one read-only query. Filter, pick columns and aggregate in
     that query: every row it returns is copied. Follow the safe-execution skill on production.
   - Data already in a single database usually needs no import: query it there with `executeSql`.
4. **Check what arrived** before computing anything, using `columns`, `sample` and `rowCount`:
   - `coverage` of `truncated` means rows are missing. Say so, or narrow the query.
   - Dates from most databases arrive as text: `CAST(created_at AS TIMESTAMP)`. Numbers written with
     a decimal comma arrive as text too: `CAST(replace(replace(v, '.', ''), ',', '.') AS DECIMAL(18,2))`.
   - Excel numbers are `DOUBLE`; a wrong header shows as odd column names.
   - `SUMMARIZE` is not available: use `count(*)`, `count(col)`, `count(DISTINCT col)`, `min` and `max`.
5. **Query with `executeSql`** on the returned `connectionId`, in DuckDB SQL, using the returned
   `relation`. The connection is read-only for you: use CTEs instead of creating tables.
6. **Check joins.** Confirm that the key is unique on the side that should be, compare the total
   before and after the join, and count the rows that found no match. Report those numbers.
7. **Save the queries that gave the answer** with `saveAnalysisQuery`: a title that says what it
   answers ("Target vs. actual by region"), the final SQL and, in `notes`, the finding, the
   assumptions and the checks made. Save after it ran and was checked, not each attempt. For SQL that
   ran on another connection, pass that `connectionId`. A saved query is never replaced: save the
   corrected one with a title that tells them apart. Keep personal data and secrets out of notes.
8. **Answer** with the result, the assumptions made and what the data does not cover, and name the
   analysis where it was saved.
9. If the user wants to go on in the editor, offer the final
   SQL with `proposeSqlEdit`. It changes the active tab, so it helps only when that tab is on the
   local analysis connection.
