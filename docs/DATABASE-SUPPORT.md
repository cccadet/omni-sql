# Database support

| Database / mechanism | Status | Mechanism and notes |
| --- | --- | --- |
| PostgreSQL | Supported | Native (`tokio-postgres`). Metadata from `information_schema` and `pg_catalog`, plans from `EXPLAIN (FORMAT JSON)`. |
| MySQL | Supported | Native (`mysql_async`), plans from `EXPLAIN FORMAT=JSON`. |
| MariaDB | Supported | The MySQL driver. Differences between server versions can limit the metadata. |
| SQL Server | Supported | Native (`mssql-rs`), plans from `SET SHOWPLAN_XML ON`. |
| Oracle | Supported | Native, Oracle's thin driver (`oracledb`): no Instant Client. `EXPLAIN PLAN` with the available row, byte, cost and time estimates and predicates. |
| SQLite | Supported | Built in (`rusqlite`): `main` and attached databases, `EXPLAIN QUERY PLAN`, optional read-only connection. See [SQLite](#sqlite). |
| CockroachDB, YugabyteDB, TimescaleDB, Supabase, Neon | Beta | The PostgreSQL driver, with each product's port, TLS rule and differences. See [Compatible databases](#compatible-databases). |
| TiDB, SingleStore | Beta | The MySQL driver. See [Compatible databases](#compatible-databases). |
| ClickHouse | Beta | HTTP interface. See [ClickHouse](#clickhouse). |
| Trino | Beta | HTTP protocol, one catalog per connection. See [Trino](#trino). |
| BigQuery | Beta | REST API, tested against an emulator. See [BigQuery](#bigquery). |
| Snowflake | Beta | SQL API, tested against an emulator. See [Snowflake](#snowflake). |
| Firestore | Beta | REST API, read-only, tested against an emulator. See [Firestore](#firestore). |
| Cassandra, ScyllaDB | Beta | CQL through the `scylla` driver. See [Cassandra and ScyllaDB](#cassandra-and-scylladb). |
| SAP HANA | Beta | Native protocol, no SAP client needed. See [SAP HANA](#sap-hana). |
| IBM Db2 (LUW) | Beta | IBM's JDBC driver, which you provide, in the JVM. See [IBM Db2](#ibm-db2). |
| Generic JDBC | Experimental | A JVM, started on first use, loads the driver JAR you provide. See [Generic JDBC](#generic-jdbc). |
| ODBC | Experimental | Needs a separately installed 64-bit driver for the target database. See [ODBC](#odbc). |
| Arrow Flight SQL | Beta | Any Flight SQL server (Dremio, GizmoSQL…) through Apache's `arrow-flight`: no extra driver to install. Queries, statements, cancellation and schema/table/column metadata. See [Arrow Flight SQL](#arrow-flight-sql). |
| MongoDB | Supported | Extended JSON `find`/`aggregate`, explicit writes, metadata, autocomplete, and `/mongo` conversion. SQL mode is read-only, with DuckDB for complex queries. See [MongoDB usage](MONGODB.md). |

## SQLite

Choose **SQLite** and pick the database file. There are no credentials.
`:memory:` is accepted for scratch work. Tick **Open read-only** to block every
write through that connection. The file must already exist: omni-sql never creates
a database because of a mistyped path. To start a new one, create an empty file
and choose it.

- Schemas are the attached databases: `main` plus any `ATTACH`ed file; `temp`
  is skipped.
- Plans use `EXPLAIN QUERY PLAN`, shown as a tree.
- The type of a column without a declared type, such as an expression, is inferred
  from its first values.
- Cancel interrupts a running query.
- MCP read-only SQL runs on a second connection opened read-only.
- `ALTER TABLE` in SQLite cannot change a column's type, nullability, default
  or the primary key; the table editor emits a comment asking you to rebuild
  the table for those changes.

## Compatible databases

Choose the product instead of PostgreSQL or MySQL: the connection then uses its
usual port and keeps its name and logo. Supabase and Neon always use an
encrypted connection. **Encrypt** verifies the server's certificate unless
**Trust server certificate** is also checked.

Rows can be edited in the grid as in PostgreSQL and MySQL.

## Databases without grid editing

The databases below open, run, cancel, browse and complete SQL. Editing rows in
the grid and dumping a schema to a SQL file are not available for them yet. With
read-only MCP access, their driver itself refuses statements that write.

### BigQuery

- **Project:** the project id that runs (and pays for) the queries.
- **Service account key:** a `.json` key file. Leave it empty to use the
  sign-in of the `gcloud` tool on this computer
  (`gcloud auth application-default login`).
- **Default dataset** and **Location** are optional.
- **Maximum bytes billed per query:** Google charges for the bytes a query
  reads, not for the rows shown. With a limit such as `10 GB`, BigQuery refuses
  a query that would read more.
- **API address:** only for an emulator.

### Firestore

Reads Google Cloud Firestore (Firebase) in Native mode, Standard edition.

- **Project:** the Firebase or Google Cloud project id.
- **Service account key:** a `.json` key file; only its path is saved. Leave it
  empty to use the sign-in of the `gcloud` tool on this computer. The account
  needs the role Cloud Datastore Viewer.
- **Database:** empty for `(default)`.
- **API address:** only for an emulator, such as `http://localhost:8080`.

Write one `SELECT` over one collection:

```sql
SELECT name, address.city AS city FROM users
WHERE active = true AND created_at >= TIMESTAMP '2026-01-01' ORDER BY created_at DESC LIMIT 50
```

- `__name__` is the document's id.
- `FROM "users/alice/orders"` reads a subcollection and `FROM "*/orders"` every
  collection named `orders`.
- Filters: comparisons, `AND`, `OR`, `NOT`, `IN`, `BETWEEN`, `IS NULL`,
  `LIKE 'prefix%'` and `ARRAY_CONTAINS(field, value)`. Quote a field whose name
  has dots or spaces.
- `COUNT(*)`, `SUM` and `AVG` work over the whole result. There is no `JOIN`,
  `GROUP BY`, `DISTINCT`, `MIN` or `MAX`; use **Analyze locally** on the result.
- `ORDER BY` leaves out the documents without that field, and `IS NULL` finds
  only fields saved as null, not missing ones. Text never equals a timestamp.
- A result keeps at most 100,000 documents or 16 MB.

**Reads and cost.** Google charges for each document read, so omni-sql reads only
when you ask:

| Action | Reads |
| --- | --- |
| Connect and list the collections | About 1 |
| Open a collection in the explorer for the first time | Up to 20 documents, to find its fields |
| Run a query | The documents shown, plus one; never more than **Row limit** plus one, except for `OFFSET`, whose skipped documents are charged too |
| Check whether a query that combines fields has its index | 1, once per kind of query |
| Check the size of a query that could pass the warning limit | 1 per 1,000 documents, up to the limit (10 for 10,000) |
| **Update statistics** on a collection | 1 per 1,000 documents, plus up to 20 |

The warning appears before the query runs and lets you run it anyway, add a
`LIMIT` or cancel. A missing index comes with Google's link to create it. Set the
limit in **Warn before reading this many documents**, or clear **Check indexes and
size before large queries** to never spend reads on checks.

### Snowflake

- **Account:** the account identifier, such as `myorg-myaccount`.
- Sign in with a private key (`.p8`, key-pair authentication), or leave it empty
  and use a programmatic access token as the password. The account's own
  password is not accepted by Snowflake's SQL API.
- **Warehouse**, **Role**, **Database** and **Default schema** are optional.

### ClickHouse

Address of the HTTP interface: port 8123, or usually 8443 with **Encrypt**.

### Trino

The database field is the catalog, optionally followed by a schema
(`hive/sales`). Trino only accepts passwords over an encrypted connection.

### Cassandra and ScyllaDB

The database field is the keyspace. **Local datacenter** is optional. CQL has no
joins and no execution plans, and Cassandra does not report how many rows a
statement changed.

### SAP HANA

Use the tenant's SQL port (for example 39041 on HANA express, 443 with
**Encrypt** on HANA Cloud).

### IBM Db2

Db2 for Linux, UNIX and Windows. IBM does not allow its JDBC driver to be bundled:
download `jcc` from IBM or Maven Central, accept its licence and choose the
`.jar` in the connection. Java 21 or later is required. Execution plans need
Db2's explain tables.

## Generic JDBC

Enter the JDBC URL, the user and the password, choose the driver's `.jar`, and
type the class that implements `java.sql.Driver`. Java 21 is needed; the Windows
packages include it.

Schemas, tables, views, columns and, where the driver reports them, primary keys
come from the standard `DatabaseMetaData`. Results are read in pages as the grid
needs them, and a running statement can be cancelled when the driver allows it.

JDBC drivers differ, so these are not available: execution plans, object
definitions, functions, indexes, foreign keys and editing rows in the grid.
SQL syntax, authentication, TLS, type conversion and metadata quality depend on the
driver you choose. Prefer the built-in driver when the database has one.

## Arrow Flight SQL

Enter the address as `grpc://host:port` (not encrypted; Dremio's default port
is 32010) or `grpc+tls://host:port` (the certificate is checked against the
operating system's trusted roots). With a user, the user and password sign in
through the Flight handshake; with no user, the password is sent as a bearer
token, for example a personal access token.

Results stay in Arrow from the server to the grid and to local analysis.
Schemas, tables and columns come from the server's `information_schema`, or
from the protocol's table listing when it has none. When the server has more
than one catalog, only the connection's current catalog is listed.

Long queries have no time limit: cancel them from the editor. The app asks the
server to stop and closes the stream; whether the work stops at once depends on
the server.

Flight SQL has no read-only transaction, so read-only MCP access relies on the
SQL check alone. Not supported: execution plans, primary keys, indexes, object
definitions, result-grid edits, transactions across statements, extra gRPC
headers, session cookies (`USE` may not last beyond its statement), results
served from another address, custom CA certificates and mutual TLS.

## ODBC

Enter a DSN or an ODBC connection string, plus the username
and password when required. Install a 64-bit ODBC driver for the target database
separately; the driver manager alone does not provide a database driver.

The adapter discovers tables, views, columns, and best-effort primary keys
through the driver's metadata APIs. It supports bounded query results and
streaming for local analysis. SQL syntax, authentication, TLS, metadata quality,
and type conversion depend on the selected driver.

Execution plans, indexes, object definitions, functions, and result-grid row
edits/inserts are not supported.
