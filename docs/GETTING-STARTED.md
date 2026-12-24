# Getting started

This page takes you from a fresh install to your first query. Install omni-sql
first: see [Installation](INSTALL.md).

## Query a file

You do not need a database to start.

1. Click **+** beside **Local analysis**, at the bottom of the sidebar, and pick a
   CSV, JSON or Parquet file. For CSV, check the preview and the delimiter, then
   choose **Import**.
2. The file becomes a dataset listed under **Local analysis**.
3. Create a DuckDB connection, only the first time: open the connection menu,
   choose **New connection**, then **DuckDB**, and save. There is nothing to fill in.
4. Click the dataset to open it in a tab, write a query and press **Ctrl+Enter**:

   ```sql
   SELECT region, count(*) AS orders, sum(total) AS revenue
   FROM orders
   GROUP BY region
   ORDER BY revenue DESC;
   ```

Datasets persist across restarts. See [Local analysis](LOCAL-ANALYSIS.md) for
exports and S3.

## Connect to a database

1. Open the connection menu in the title bar (**Ctrl+Alt+O**) and choose
   **New connection**.
2. Pick the database type and fill in host, port, database, user and password.
   Optionally choose a folder, an environment, SSL settings and which schemas
   to load.
3. Choose **Test connection**, then **Save connection**.
4. In the sidebar, click **Load metadata**.

![The new connection dialog, with the database types and the connection's details](images/app/new-connection.png)

The sidebar now lists the connection's schemas, tables, views and functions.
Double-click a table to open a `SELECT`, or open a new SQL tab and start typing:
completion knows your tables and columns. Connection options are covered in
[Connections](CONNECTIONS.md), and per-database notes in
[Database support](DATABASE-SUPPORT.md).

## Run and inspect queries

- **Ctrl+Enter** runs the selection, or the statement under the cursor.
  **Ctrl+Shift+Enter** runs every statement in the tab.
- Results appear below the editor. Filter, sort, page and export them, and
  raise the **Row limit** in the toolbar when you need more rows.
- **Explain** (**Ctrl+E**) shows the execution plan where the database supports it.
- Statements that can remove data (`DROP`, `TRUNCATE`, `DELETE` without
  `WHERE`, …) ask for confirmation first.

More in [SQL editor](SQL-EDITOR.md).

## Join a query result with a file

After running a query, choose **Analyze locally → Copy into DuckDB…** and name the
dataset. It appears under **Local analysis**, where you can join it with imported
files in a tab of the DuckDB connection. The [database + CSV tutorial](demo/README.md) walks through
a complete example.

## Next steps

- Connect an AI assistant with the [MCP integration](MCP.md).
- Query MongoDB natively or with SQL: [MongoDB](MONGODB.md).
- Learn the [keyboard shortcuts](SHORTCUTS.md).
