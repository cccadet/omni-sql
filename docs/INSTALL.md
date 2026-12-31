# Installation

omni-sql is packaged for **Windows 10/11 x64** and, in beta, for
[macOS](#macos). On Windows, get it from the
[Microsoft Store](https://apps.microsoft.com/detail/9PF4NQLD6DF6), or with
[WinGet](https://learn.microsoft.com/windows/package-manager/winget/):

```powershell
winget install cccadet.omni-sql
```

A new version usually reaches WinGet within a day. You can also download the
installer or the portable archive from the
[latest release](https://github.com/cccadet/omni-sql/releases/latest) and verify it
against the release's `SHA256SUMS`.

Java (for JDBC) and an ODBC driver manager come with omni-sql or with Windows; you do not need a database
client. Generic JDBC and ODBC connections still need their database drivers
(see [Database support](DATABASE-SUPPORT.md)).

Linux is not packaged; you can build the app from source
([Building](BUILDING.md)).

## Microsoft Store

Microsoft signs this version, so Windows does not warn about it, and the Store
updates it. It has no beta versions.

It keeps its own connections, tabs and history, apart from an installed or portable
copy. When there is one, the first start offers to
[import its data](CONNECTIONS.md#from-the-installed-app-to-the-microsoft-store-version),
saved passwords included. **Uninstalling the Store version deletes its data.**

## Installer and portable copy

Download and run `omni-sql_<version>_x64-setup.exe` from the release. It installs
for the current user in
`%LOCALAPPDATA%\omni-sql`. Installed copies update themselves: when a new
version is out, a button in the status bar downloads it, checks its signature
and installs it. The executable is not code-signed, so Windows or an antivirus may
warn about it (see [Troubleshooting](TROUBLESHOOTING.md#an-antivirus-closes-omni-sql)).
The project is applying for free signing by SignPath Foundation: see the
[code signing policy](CODE-SIGNING-POLICY.md).

To be offered beta versions, turn on **Settings → General → Receive beta
versions**; it is already on in an installed beta.

The `x64-portable.zip` archive runs without an installer or administrator
rights. Extract the whole `omni-sql` folder (running it from inside the ZIP does
not work) and start `omni-sql.exe`. When an update is available, the portable
copy opens the release page: close omni-sql, extract the new archive and replace
the old folder.

## macOS

The macOS app is in beta: it is tested automatically on macOS 15, and has had
little use by people. It is built for macOS 12 or later.

1. From the [releases](https://github.com/cccadet/omni-sql/releases), download
   `omni-sql_<version>_aarch64.dmg` for Apple silicon (M1 or later) or
   `omni-sql_<version>_x64.dmg` for Intel.
2. Open it and drag omni-sql to Applications.
3. The app is not notarized by Apple, so macOS blocks it the first time. Try to
   open it once, then go to **System Settings → Privacy & Security** and choose
   **Open Anyway**. Do this only for a file downloaded from this project's
   releases; `SHA256SUMS` there lets you check it.

Passwords stay in the macOS Keychain. After an update, macOS may ask whether the
new version can read them, because the app has no Apple certificate.

When a new version is out, a button in the status bar opens its release page:
download the disk image and replace the app. v0.28 does not update to this app
by itself. Shortcuts use Cmd where Windows uses Ctrl.

## Coming from v0.28 or earlier

The native app replaces the previous one (Tauri) in place: the installer, or
the automatic update from v0.28, keeps the same folder, shortcut and uninstall
entry. On first start it imports connections, folders, environments, tabs,
history, settings and local DuckDB datasets; passwords stay in Windows
Credential Manager. MCP clients must point to the new command: a dialog on
first start shows the `mcpServers` entry to use (see [MCP](MCP.md)).

## Where data is stored

Connections and passwords are shared between an installed and a portable copy
on the same account. The Microsoft Store version keeps the first three in
`%LOCALAPPDATA%\Packages\<its package>\LocalState\omni-sql` instead, and its
passwords under `dev.omnisql.store`.

| Data | Windows | macOS |
| --- | --- | --- |
| Connections, tabs, history, settings and metadata cache | `%APPDATA%\omni-sql\omni-sql.db` | `~/Library/Application Support/omni-sql/omni-sql.db` |
| Local DuckDB datasets | `%APPDATA%\omni-sql\analysis` | `~/Library/Application Support/omni-sql/analysis` |
| Log (no SQL, data or passwords) | `%APPDATA%\omni-sql\logs` | `~/Library/Application Support/omni-sql/logs` |
| Passwords | Credential Manager (`dev.omnisql`) | Keychain (`dev.omnisql`) |

The previous app's folders (`%LOCALAPPDATA%\dev.omnisql`, `%APPDATA%\dev.omnisql`
and `%USERPROFILE%\.local\share\omni-sql`) are only read during that first
import. To report a problem, see [Troubleshooting](TROUBLESHOOTING.md).

The licenses of the libraries inside omni-sql are in
`THIRD-PARTY-LICENSES.txt`, in the program folder (on macOS, in
`omni-sql.app/Contents/Resources`).

Copying the program folder to another machine does not move connections or
passwords; export them from the connection menu instead (passwords are not
exported; see [Connections](CONNECTIONS.md#export-and-import)). To remove omni-sql completely, uninstall it (or delete the portable
folder, or the app on macOS) and delete the locations above.
