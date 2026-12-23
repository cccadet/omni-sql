# SQL editor

The editor knows the active connection's dialect and metadata. Each tab is bound to one connection, shown in the tab title.

![SQL editor walkthrough: schemas, autocomplete, results, and PostgreSQL execution plans](images/release-visuals/omni-sql-demo.gif)

## Running SQL

| Action | Shortcut |
| --- | --- |
| Run the selection or the statement under the cursor | **Ctrl+Enter** |
| Run every statement in the tab, in order | **Ctrl+Shift+Enter** |
| Preview the CTE under the cursor | **Ctrl+Alt+Enter** |
| Format the SQL | **Ctrl+Alt+L** (configurable) |
| Save the tab to a `.sql` file | **Ctrl+S** |
| Show the execution plan | **Ctrl+E** |
| Cancel the running query | **Ctrl+Shift+C** |

Long-running queries can be cancelled where the driver supports it, and while omni-sql is in the background
a query that takes 10 seconds or more shows a desktop notification when it ends.

**Variables:** write `:name` in a statement and omni-sql asks for its value
before running. Values are inserted as text literals (`:name` becomes
`'value'`). PostgreSQL casts like `::int` and text inside strings or comments
are not treated as variables.

**Safety checks:** before running `DROP`, `TRUNCATE`, `ALTER TABLE … DROP`, or
`DELETE`/`UPDATE` without `WHERE` (and native MongoDB updates or deletes),
omni-sql shows the statements and asks you to confirm. Dropping an object
requires typing its name. For warning-level statements you can stop the warning
for one connection, except in the production environment, which always asks;
**Settings → General → Warn again** undoes it.

**History:** every execution is kept in the history (**History** in the tab's
toolbar), where you can search it, copy past SQL or open it in a new tab.

## Completion

Completion combines the connection's cached metadata with the SQL you are
writing:

- Schemas, tables, views, columns and functions in context, with PK/FK badges,
  data types, `NOT NULL`, foreign-key targets and column descriptions.
- Columns projected by CTEs and subqueries, tagged with the CTE name.
- Keywords and functions of the active dialect.

![Completion listing the columns projected by a CTE](images/CTE_columns.png)

Completion runs inside the app on every keystroke, CTE columns included; it
needs no extra process.

Refresh a connection's metadata from the sidebar after schema changes.

## CTE preview

A **Preview** lens appears above each common table expression. It runs that CTE
together with the CTEs before it and shows its rows in the results grid, without
changing the editor text or the history (**Ctrl+Alt+Enter** previews the CTE
under the cursor). The usual row limit, cancellation,
variables and safety checks apply. Previews are refused for data-modifying CTEs
(`INSERT`, `UPDATE`, `DELETE`, `MERGE`) and on MongoDB.

## Templates and quick fixes

Type `/catalog` to browse SQL templates for the active dialect, grouped by data,
schema, indexes, security, transactions and diagnostics. `/catalog insert`, for
example, inserts an **Insert row** example.

When a statement uses syntax from another dialect, a diagnostic can offer a quick
fix that rewrites it for the active database. When the database rejects a
statement and says where, that place is underlined.

![Dialect quick fix offered for a PostgreSQL statement](images/transpile_02.png)

## Formatting

Formatting follows the active dialect. Change keyword, function, type and
identifier case and the indentation (2 or 4 spaces, or tabs) in
**Settings → Formatting**.

## Results

- Filter, sort and page results; choose visible columns; hover a header to see
  the column's type and description.
- **Export CSV** writes the displayed rows with the delimiter you choose. To
  export every row of a large result, use [local analysis](LOCAL-ANALYSIS.md).
- Navigate cells with the arrow keys, **Home**/**End** and **Page Up**/**Page Down**.

### Editing rows

When a result comes from a single table with a primary key, cells become
editable: double-click a cell to change it (**Enter** keeps the value,
**Escape** drops it), use the pencil to edit the whole row, or **Add row** to
insert one. With quick edit on, one click edits a cell. Edits are held as pending changes until you choose
**Apply** (or **Discard**), and each update must affect exactly one row or it is
rolled back. Generic JDBC, ODBC and Arrow Flight SQL
results are read-only.

## Execution plans

**Explain** (**Ctrl+E**) shows the plan without running the query, where supported:

| Database | Plan source |
| --- | --- |
| PostgreSQL | `EXPLAIN (FORMAT JSON)` |
| MySQL / MariaDB | `EXPLAIN FORMAT=JSON` |
| SQL Server | `SET SHOWPLAN_XML ON` in an isolated transaction |
| Oracle | `EXPLAIN PLAN`, with row, byte, cost and time estimates and predicates |
| MongoDB | Native explain, plus the DuckDB plan when both engines are used |

## Appearance

The header button switches between light and dark themes. **Settings** offers
the grid density and the interface language (English, Portuguese or Simplified Chinese).
