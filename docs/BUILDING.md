# Building and releasing

## Host dependencies

- Rust: the toolchain pinned in `rust-toolchain.toml` (1.100 or newer;
  `gpui-kit` needs it). `rustup` installs it on the first build.
- Windows: [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/)
  with the C++ workload (native crates compile C/C++; DuckDB only in release
  builds).
- macOS: Xcode's command line tools and unixODBC (`brew install unixodbc`).
  On Intel, also set `MACOSX_DEPLOYMENT_TARGET=12.0`: the SQL Server driver does
  not build for the older macOS that Rust assumes there.
- Linux (Debian or Ubuntu names):

  ```bash
  sudo apt install build-essential clang cmake pkg-config unixodbc-dev libssl-dev \
    libdbus-1-dev libfontconfig-dev libfreetype-dev libxkbcommon-dev \
    libxkbcommon-x11-dev libx11-xcb-dev libxcb1-dev libwayland-dev
  ```

  The core crates need only the C/C++ toolchain and `unixodbc-dev`. To run the
  window: `libvulkan1` and a Vulkan driver (`mesa-vulkan-drivers`).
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

## Windows package

```powershell
cargo dist
./scripts/package-windows.ps1 -Version 0.30.0
```

The script builds the JDBC jar, downloads the Temurin 21 JRE pinned in
`distribution/windows/jre.json` (checked against its SHA-256; the eMudhra and
Comodo AAA roots are removed from its trust store), collects the licenses of the
libraries in the package (`scripts/third-party-licenses.ps1`) and writes to
`target/package/out`:

- `omni-sql_<version>_x64-setup.exe`: the NSIS installer
  (`distribution/windows/omni-sql.nsi`, needs NSIS 3). Per user, in
  `%LOCALAPPDATA%\omni-sql`, with the previous app's uninstall entry and
  shortcut, so it replaces that app in place: the old `resources` folder goes
  away, user data stays (also `%LOCALAPPDATA%\dev.omnisql`, which the first
  start imports). Flags: `/S` silent, `/P` passive, `/UPDATE` keep
  shortcuts, `/R` start the app when done, `/D=<folder>`.
- `omni-sql_<version>_x64-portable.zip`: the same files and a `.portable`
  marker; a portable copy offers updates by opening the release page.

`scripts/test-windows-installer.ps1` installs, checks and uninstalls it on a
throwaway machine (the release workflow runs it), optionally over an
installed previous version as its updater would.

### Microsoft Store package

```powershell
./scripts/package-msix.ps1 -Version 1.0.0
```

It makes `target/package/store/omni-sql_<version>_x64-store.msix` from the files
staged above (needs the Windows SDK), and `scripts/test-msix.ps1` tests it on a
throwaway machine. How the Store version differs and how to submit it:
[distribution/msix](../distribution/msix/README.md).

## macOS package

```bash
bash scripts/package-macos.sh 0.31.0
bash scripts/test-macos-app.sh target/package/out/omni-sql_0.31.0_aarch64.dmg 0.31.0
```

The first script builds the app for the Mac's own processor and writes
`target/package/out/omni-sql_<version>_<aarch64|x64>.dmg`. Inside the app are
DuckDB's official library, unixODBC (built from source, so that it runs on
macOS 12), the JDBC jar and the Temurin JRE; the downloads are pinned in
`distribution/macos/dependencies.json`. It needs Java 21, `jq` and PowerShell.

The signature is ad hoc, the least that Apple silicon accepts. Without an Apple
Developer certificate and notarization, macOS asks the user to allow the app
([Installation](INSTALL.md#macos)).

The second script installs the app into a temporary folder, with its own data,
and checks its libraries, the JRE, the window and MCP. It opens the window for a
few seconds.

## Linux package

On Ubuntu 22.04, because the package needs the glibc of the system that builds it
or a later one:

```bash
bash scripts/package-linux.sh 1.0.0
docker run --rm -v "$PWD:/src" -w /src ubuntu:24.04 bash scripts/test-linux-package.sh \
  target/package/out/omni-sql_1.0.0_amd64.deb 1.0.0 shots
```

The first script writes `target/package/out/omni-sql_<version>_amd64.deb`: the app,
DuckDB's official library, the JDBC jar and the Temurin JRE pinned in
`distribution/linux/dependencies.json`, in `/usr/lib/omni-sql`. It needs Java 21,
`jq` and PowerShell. The package has the previous app's name, so it replaces it.

The second installs the package on a throwaway system (over a previous package, given
as a fourth argument) and checks its libraries, the JRE, the window on X11 and on
Wayland, MCP and the removal.

## Updates

The app checks `releases/latest/download/latest.json` 10 seconds after
starting and every 6 hours (`apps/omni-sql/src/update.rs`); with "Receive
beta versions" in Settings it also reads
`releases/download/beta-channel/latest.json`. A newer version shows a button
in the status bar; it downloads the installer, checks its minisign signature
against the key built into the app and runs it with `/P /UPDATE /R`. The
manifest format, the key and the installer flags are the previous (Tauri)
app's, so v0.28 installs update to the native app. The Microsoft Store updates its
own version, which makes no checks. On macOS and Linux the button opens the release page:
the manifest has no entry for them, so v0.28 there stays on its version.

## Releases

`.github/workflows/release.yml`, apart from CI, on a tag:

The macOS app, for both processors, and the Linux package are built and tested in
the same workflow, and a release needs them as much as the Windows installer.

- `vX.Y.Z`: waits for ci.yml to succeed on `main` for the tagged commit,
  builds and tests the installer (also as an update over v0.28.0), signs it
  with the `TAURI_SIGNING_PRIVATE_KEY` secret, checks the signature with the
  app's key, publishes the release with `latest.json` and `SHA256SUMS`, and
  submits the WinGet update (`WINGET_TOKEN`). The Store package, in the
  `store-package` artifact, is submitted by hand.
- `vX.Y.Z-beta.N`: a commit of `develop` with green CI and the database
  integration published for it; a prerelease, and its `latest.json` goes to
  the `beta-channel` release.
- A pull request that changes the packaging builds and tests it without
  signing or publishing.

Rules:

1. `Cargo.toml`'s workspace version must equal the tag (`0.30.0-beta.1` for a
   beta): the app compares its own version with the update's.
2. User-facing notes go in `docs/releases/vX.Y.Z.md` (see the
   [template](releases/TEMPLATE.md)), ending with a Full Changelog compare link,
   inside the PR so the merge commit is the tagged commit. The pre-push hook
   refuses a `v*` tag without them; the release body is read from them.
3. Features bump the minor version and reset the patch; fixes-only releases
   bump the patch. Never overwrite a pushed release tag.

Steps of a beta:

1. Commit the version and the notes to `develop` and push.
2. On that commit, run `bash scripts/integration-native.sh --publish` (needs
   Docker; see [Testing](TESTING.md#database-integration)).
3. Push the tag. The workflow waits for CI if it is still running. If the
   integration was missing, publish it and re-run the failed job.

Steps of a stable release: after a short manual check of the last beta, open the
PR from `develop` to `main` with only the version and notes changed since that
beta, merge it with a merge commit, and tag the merge commit.

The required checks in the branch protection of `main` are job names of `ci.yml`:
update them there when a job is renamed.

The winget manifests of past releases stay in `distribution/winget`.
