# Test databases

Docker fixtures with fictional data for the live tests of the native app.

For the full, evidence-producing run use `bash scripts/integration-native.sh`
from the repository root (see [Testing](../../docs/TESTING.md)). The commands
below are for investigating one path by hand.

## Services

| Service | Image | Port | User / password |
| --- | --- | --- | --- |
| `postgres` | `postgres:16` | 5432 | `omni` / `omni` (database `omni_test`) |
| `mysql` | `mysql:8` | 3306 | `omni` / `omni` (database `omni_test`) |
| `mariadb` | `mariadb:11.4` | 3307 | `omni` / `omni` |
| `mssql` | `mssql/server:2022-latest` | 1433 | `sa` / `Omni!2024` (database `omni_test`) |
| `oracle` | `gvenzl/oracle-xe:21-slim` | 1521 | `OMNI` / `omni` (service `XEPDB1`) |
| `mongo` | `mongo:8` | 27017 | `omni_root` / `omni_root` (admin) |
| `h2` | local build (`./jdbc-h2/`) | 9092 | `omni` / `omni` |
| `flight-sql` | `gizmodata/gizmosql` (DuckDB) | 31337 | `omni` / `omni` (schema `sales` only) |
| `minio` + `minio-fixtures` | MinIO | 9000 | `omni_test` / `omni_test_secret` |

Using the Oracle image means accepting the Oracle license; it is the slowest to
become healthy. H2 has no native adapter and is reached through generic JDBC:
on start, the container copies its driver to `./drivers/h2.jar`, which the
JDBC live test loads.

Every relational database gets the same schema: `customers`, `products`,
`orders` and `order_items` with PKs/FKs, the `order_summary` view, a
`get_customer_total(customer_id)` function (not on H2) and indexes on
`orders.customer_id` and `order_items.order_id`.

## Live tests

```bash
cd docker/test-dbs
docker compose up -d --wait postgres mysql mariadb mssql oracle h2 mongo minio
docker compose run --rm mssql-init
docker compose run --rm h2-init
docker compose run --rm minio-fixtures
cd ../..
(cd services/jvm-sidecar && ./gradlew jar)     # for the JDBC test
OMNI_SQL_LIVE=1 cargo test --workspace --test live              # one driver: add its name, e.g. `postgres`
OMNI_SQL_LIVE=1 cargo test --workspace --test live_edit
OMNI_SQL_LIVE=1 cargo test --workspace --test live_analysis
```

The tests keep secrets in a temporary keyring file and use their own tables or
read-only queries. `docker compose down -v` removes the containers and data;
use it to recreate a database initialized with bad data. Ports 5432, 3306,
3307, 1433, 1521, 9092, 27017 and 9000 must be free.

ODBC: on Windows the live test uses the "SQL Server" ODBC driver that ships
with Windows against the `mssql` fixture; elsewhere set
`OMNI_SQL_ODBC_CONNECTION` to a connection string, or the test says it was
skipped.

## One database at a time

`docker-compose.engines.yml` holds the databases that would not fit in memory or
on disk together. Start one, test it and remove it:

```bash
docker compose -f docker/test-dbs/docker-compose.engines.yml up -d --wait clickhouse
OMNI_SQL_LIVE=1 OMNI_SQL_LIVE_ENGINES=clickhouse cargo test --workspace --test live clickhouse
docker compose -f docker/test-dbs/docker-compose.engines.yml --profile clickhouse down -v
```

| Service | Port | User / password |
| --- | --- | --- |
| `cockroachdb` | 26257 | `root`, no password |
| `yugabytedb` | 5434 | `yugabyte`, no password |
| `timescaledb`, `supabase` | 5435, 5436 | `postgres` / `omni` |
| `tidb` | 4000 | `root`, no password |
| `singlestore` | 3317 | `root` / `omni` |
| `bigquery` (emulator) | 9050 | project `test`, no credentials |
| `snowflake` (emulator) | 8086 | no credentials |
| `firestore` (emulator) | 8087 | any project id, no credentials |
| `clickhouse` | 8123 | `omni` / `omni` |
| `trino` | 8085 | any user, no password |
| `cassandra`, `scylladb` | 9042, 9043 | none |
| `hana` | 39041 | `SYSTEM` / `Omni2024Test` |
| `db2` | 50000 | `db2inst1` / `omni2024` |

Three images ask you to accept their vendor's licence. SAP HANA express starts
only with `OMNI_SQL_HANA_LICENSE_FLAG=--agree-to-sap-license` and Db2 only with
`OMNI_SQL_DB2_LICENSE=accept`; using the SingleStore development image means
accepting its terms. HANA needs 8 GB for itself. The Db2 test also needs IBM's
JDBC driver: put its path in `OMNI_SQL_TEST_DB2_JAR`.

## S3

MinIO fixtures write CSV, Parquet, Delta, Iceberg and DuckLake to bucket
`omni-test` and CSV to `omni-extra` (`docker compose logs minio-fixtures` shows
"S3 fixtures ready"). If pulling MinIO fails with 401, add
`-f docker-compose.yml -f docker-compose.s3-moto.yml` to use the S3-compatible
Moto server with the same buckets and credentials.

In the app, create an **S3** connection with buckets `s3://omni-test` and
`s3://omni-extra`, region `us-east-1`, endpoint `http://127.0.0.1:9000` and the
credentials above. Tables found: `orders.csv`, `orders.parquet`,
`orders_delta` and `orders_iceberg` (two tables named `orders` get their format
as a suffix) in `omni-test`, and `customers.csv` in `omni-extra`.

DuckLake: catalog `s3://omni-test/ducklake/omni.ducklake` (a DuckDB catalog
file, written with DuckDB 2.0.1) with data under
`s3://omni-test/ducklake/data/`; it holds table `main.orders`. Choose the
DuckDB catalog with that path for the DuckLake source.

## Connections in the app

Create them in the connection dialog with the addresses and users above (for
example PostgreSQL `127.0.0.1:5432/omni_test`). To keep them away from your own
data, start the app with a temporary `OMNI_SQL_DB` and
`OMNI_SQL_DEV_KEYRING_FILE` (see [Development](../../docs/DEVELOPMENT.md)).
