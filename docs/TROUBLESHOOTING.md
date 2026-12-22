# Troubleshooting

## Using the app

### Connections fail

- Check host, port, database, user, password and TLS settings with the
  database vendor's own client first.
- Read the error in the app. The app logs to stderr (level from
  `OMNI_SQL_LOG`, for example `OMNI_SQL_LOG=debug`); on Windows the window has
  no console, so redirect it: `omni-sql.exe 2> omni-sql.log`. Diagnostics
  deliberately omit passwords.
- Generic JDBC needs Java 21+, a readable driver JAR, the exact driver class
  name and a compatible JDBC URL. `driver-missing`, credential, network and
  SQL-state errors identify the usual causes.
- ODBC needs a 64-bit driver for the target database; the driver manager alone
  is not enough.

### JDBC: Java or the bridge jar is not found

The app looks for Java in the bundled `runtime/jre`, `OMNI_SQL_JAVA_HOME`,
`JAVA_HOME`, the usual install folders and `PATH`, and needs Java 21 or newer.
The jar is found through `OMNI_SQL_JDBC_JAR`, beside the executable, or in
`services/jvm-sidecar/build/libs` of a checkout. Other databases do not use
Java.

### Analytical import rejected a value

The driver cannot preserve the value's precision. Cast the column to text in the
source SQL; see [type fidelity](LOCAL-ANALYSIS.md#type-fidelity).

### An antivirus closes omni-sql

The Windows executable is not code-signed, so behavior-based protection may
stop it: Bitdefender's Advanced Threat Defense did so while about 1 MB of text
was being copied, in an automated test. The app disappears and
`omni-sql.exe` stays locked until Windows restarts, when it may be deleted.
Your data (`%APPDATA%\omni-sql`) is not touched. Reinstall from the
[releases page](https://github.com/cccadet/omni-sql/releases), checking the
file against `SHA256SUMS`, and add an exception for `omni-sql.exe` itself, not
for its shortcut, before opening it. Reporting the false positive to the
antivirus vendor helps everyone.

### MCP client cannot connect

The client runs `omni-sql mcp`, which only works while the omni-sql window is
open; start the app, then reconnect the client. The configuration (the
executable path and `mcp`) does not change between runs; copy it from the
**MCP** panel. See [MCP.md](MCP.md).

## Development

### Build prerequisites

Confirm the Rust toolchain from `rust-toolchain.toml` and the platform packages
in [BUILDING.md](BUILDING.md#host-dependencies). A build that suddenly takes
many minutes is usually DuckDB being rebuilt because the cargo flags or feature
set changed; keep using the same command (for example `--workspace`).

### Gradle `PKIX path building failed`

A corporate SSL inspection CA is usually trusted by Windows but not the JDK. Do
not disable certificate validation; point Gradle at the Windows trust store:

```powershell
$env:JAVA_OPTS='-Djavax.net.ssl.trustStoreType=Windows-ROOT'
.\gradlew.bat jar
```

On other platforms, follow your organization's JDK trust-store procedure.

### Ports

The app opens no port of its own. Only the optional MCP HTTP listener uses one
(`127.0.0.1:41922` by default, chosen in the MCP panel); if it is taken, pick
another port there.
