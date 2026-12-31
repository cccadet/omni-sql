# SQL editor

The editor knows the active connection's dialect and metadata. Each tab is bound to one connection, shown in the tab title.

![The omni-sql window: database objects, a query with a CTE in the editor, and its rows in the results grid](images/app/workspace-dark.png)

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

![Completion listing the columns projected by a CTE](images/app/cte-completion.png)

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
example, inserts an **Insert row** example. In MongoDB the templates are native commands, or
SELECTs when **SQL mode** is on.

When a statement uses syntax from another dialect, a diagnostic can offer a quick
fix that rewrites it for the active database (**Ctrl+.**). When the database rejects a
statement and says where, that place is underlined.

![Dialect quick fix offered for a PostgreSQL cast on SQLite](images/app/dialect-quick-fix.png)

## Formatting

Formatting follows the active dialect. Change keyword, function, type and
identifier case and the indentation (2 or 4 spaces, or tabs) in
**Settings → Formatting**.

## Results

- Filter, sort and page results; choose visible columns; hover a header to see
  the column's type and description.
- **Export CSV** writes the rows of the result with the delimiter you choose, up to
  the tab's **Row limit** (10 to 10,000 rows).
- Navigate cells with the arrow keys, **Home**/**End** and **Page Up**/**Page Down**.

### Editing rows

When a result comes from a single table with a primary key, cells become
editable: double-click a cell to change it (**Enter** keeps the value,
**Escape** drops it), use the pencil to edit the whole row, or **Add row** to
insert one. With quick edit on, one click edits a cell. Edits are held as pending changes until you choose
**Apply** (or **Discard**), and each update must affect exactly one row or it is
rolled back. Editing works on PostgreSQL, MySQL,
MariaDB, SQL Server, Oracle, SQLite and the databases compatible with them; see
[Database support](DATABASE-SUPPORT.md) for the others.

![A changed cell waiting for Apply or Discard](images/app/row-editing.png)

## Tables, structure and dumps

The menu of an object in the sidebar opens its first 100 rows, shows its DDL and its
**Table info…**, and offers:

- **Create table…** and **Structure…**: edit columns and indexes in a dialog. It
  writes the SQL for your database and you run it.
- **Dump…** and **Dump schema…**: save the structure, the data as `INSERT`s, or both
  to a SQL file. Functions and procedures are not included. On SQL Server,
  `IDENTITY` columns become regular columns and `CHECK` constraints are left out.

## Execution plans

**Explain** (**Ctrl+E**) shows the plan without running the query, where supported:

| Database | Plan source |
| --- | --- |
| PostgreSQL | `EXPLAIN (FORMAT JSON)` |
| MySQL / MariaDB | `EXPLAIN FORMAT=JSON` |
| SQL Server | `SET SHOWPLAN_XML ON` in an isolated transaction |
| Oracle | `EXPLAIN PLAN`, with row, byte, cost and time estimates and predicates |
| SQLite | `EXPLAIN QUERY PLAN`, as a tree |
| ClickHouse, Trino, Snowflake, SAP HANA | The database's own `EXPLAIN` |
| BigQuery | A dry run, with the bytes the query would read |
| Firestore | The indexes the query uses, without running it (1 read) |
| IBM Db2 | `EXPLAIN PLAN`; needs Db2's explain tables |
| MongoDB | Native explain, plus the DuckDB plan when both engines are used |

Cassandra, ScyllaDB, Arrow Flight SQL, JDBC and ODBC have no plans.

## Appearance

The button in the title bar switches between light and dark themes. **☰ → Settings…** offers
the grid density and the interface language (English, Portuguese or Simplified Chinese).
