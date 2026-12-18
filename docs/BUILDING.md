# Building and releasing

## Host dependencies

- Rust: the toolchain pinned in `rust-toolchain.toml` (1.100 or newer;
  `gpui-kit` needs it). `rustup` installs it on the first build.
- Windows: [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/)
  with the C++ workload (native crates compile C/C++; DuckDB only in release
  builds).
- Linux: a C/C++ toolchain and `unixodbc-dev` for the core crates. The GPUI
  window has not been built on Linux in this repository yet; its system
  packages (X11/Wayland, Vulkan, fontconfig) still have to be listed here.
- Java 21+ only to build the JDBC bridge (`services/jvm-sidecar`) and to use
  JDBC connections.

Node is not needed for the app; only the documentation site uses it (see
[Development](DEVELOPMENT.md#documentation-site)).

## Build

```bash
cargo build --release -p omni-sql-app --features bundled-duckdb
cd services/jvm-sidecar && ./gradlew jar      # only for JDBC
```

`bundled-duckdb` compiles DuckDB into the executable (several minutes). Without
it the build links the prebuilt DuckDB like development builds do, and
`duckdb.dll` (`libduckdb.so`, `libduckdb.dylib`) has to ship beside the
executable.

`.cargo/config.toml` has both as aliases: `cargo dist` (the line above) and
`cargo dist-local` (prebuilt DuckDB). Always build releases through them: the
same flags every time keep the release cache valid.

The executable is `target/release/omni-sql` (`omni-sql.exe` on Windows). For
JDBC, put `omni-sql-sidecar.jar` beside it (or set `OMNI_SQL_JDBC_JAR`); a JRE
in `runtime/jre` beside it is used before any installed Java.

## Releases

The previous app's installers, updater and release workflows were built on
Tauri and were removed with it. Packaging the native app (Windows installer,
macOS bundle and signing, Linux package, bundled JRE and JDBC jar, updates and
winget) is not defined yet; until it is, there is no release workflow. The
rules below still apply to the release that will use it:

1. User-facing notes go in `docs/releases/vX.Y.Z.md` (see the
   [template](releases/TEMPLATE.md)), ending with a Full Changelog compare link,
   inside the PR so the merge commit is the tagged commit. The pre-push hook
   refuses a `v*` tag without them.
2. Features bump the minor version and reset the patch; fixes-only releases
   bump the patch. Never overwrite a pushed release tag.

The winget manifests of past releases stay in `distribution/winget`.
