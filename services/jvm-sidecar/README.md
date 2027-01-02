# JDBC bridge (JVM)

Kotlin, JDBC only. The app starts `java -jar omni-sql-sidecar.jar` the first
time a JDBC connection is used and talks to it over stdin/stdout: one JSON
request per line, one JSON response per line, matched by `id`. There is no
port and no token. Java 21 or newer is required.

| Operation | Purpose |
| --- | --- |
| `connect` | Load the driver `.jar` and class, open a connection; answers the server's `product` and `version`. Optional: `properties` for the driver, and `trustServer` (`host`, `port`, `property`) to give it the certificate the server presents |
| `ping` | `isValid` on an open connection |
| `execute`, `fetch` | Run SQL and read the result in pages (at most 10,000 rows per page; wide rows end a page early) |
| `cancel` | Cancel the running statement and close its cursor |
| `release` | Close the open cursor |
| `transaction` | `action`: `begin` (autocommit off), `commit` or `rollback` (then on again) |
| `close` | Close a connection |
| `schemas`, `introspect` | Metadata through `DatabaseMetaData` (with the OpenEdge path) |

Responses are `{"id", "ok": true, …}` or
`{"id", "ok": false, "causeTag", "message", "sqlState"}`. Anything a driver
prints to `System.out` goes to stderr so it cannot corrupt the protocol. End of
stdin closes every connection and stops the JVM.

## Build and test

```bash
./gradlew test jar         # gradlew.bat on Windows
```

The jar is `build/libs/omni-sql-sidecar.jar`. The app looks for it in
`OMNI_SQL_JDBC_JAR`, beside the executable, then in this build folder of a
checkout. Java comes from the bundled `runtime/jre`, `OMNI_SQL_JAVA_HOME`,
`JAVA_HOME`, the usual install folders, then `PATH`.

Without a local JDK the tests also run in a container:

```bash
docker run --rm -v "$PWD:/w" -w /w eclipse-temurin:21-jdk ./gradlew --no-daemon test jar
```

The Rust side is `crates/omni-drivers/src/jdbc.rs`; its live test runs against
the H2 fixture in [docker/test-dbs](../../docker/test-dbs/README.md).
