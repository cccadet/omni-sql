# Troubleshooting

## Using the app

### Connections fail

- Check host, port, database, user, password and TLS settings with the
  database vendor's own client first.
- Read the error in the app: connection and query errors are shown there and
  are not written to the log.
- Generic JDBC needs Java 21+, a readable driver JAR, the exact driver class
  name and a compatible JDBC URL. `driver-missing`, credential, network and
  SQL-state errors identify the usual causes.
- ODBC needs a 64-bit driver for the target database; the driver manager alone
  is not enough.

### The app closes by itself or does not open

Send the log file with your report: **☰ → Show log file**, or
`%APPDATA%\omni-sql\logs\omni-sql.log` if the window does not open
(`~/Library/Application Support/omni-sql/logs/omni-sql.log` on macOS,
`~/.local/share/omni-sql/logs/omni-sql.log` on Linux). It stays on
your computer until you send it, and takes at most two files of 1 MB.

- It has the version, when the app started and closed, the app's own warnings
  and, after an internal error (`PANIC`), the place in the code. It leaves out
  SQL, results and passwords; a warning may name a folder or a server.
- "started" without a "closed" of the same process means that the app did not
  close normally. An `ERROR` or `PANIC` line says why. Without one, it was ended
  by Windows, by another program or by a crash outside our code: look for `omni-sql.exe` in Windows' Event Viewer (Windows Logs → Application)
  and in your antivirus.
- For more detail, start it from a terminal with `OMNI_SQL_LOG=debug` and
  redirect the console: `omni-sql.exe 2> debug.log`. Unlike the log file,
  that output may contain SQL and names from your databases: read it before
  you send it.

### JDBC: Java or the bridge jar is not found

The app looks for Java in the bundled `runtime/jre`, `OMNI_SQL_JAVA_HOME`,
`JAVA_HOME`, the usual install folders and `PATH`, and needs Java 21 or newer.
The jar is found through `OMNI_SQL_JDBC_JAR`, beside the executable, or in
`services/jvm-sidecar/build/libs` of a checkout. Other databases do not use
Java.

### Analytical import rejected a value

A value does not fit the type of its column. Cast the column to text in the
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
