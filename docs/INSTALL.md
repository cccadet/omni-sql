# Installation

omni-sql is packaged for **Windows 10/11 x64**. Get it from the
[Microsoft Store](https://apps.microsoft.com/detail/9PF4NQLD6DF6), or with
[WinGet](https://learn.microsoft.com/windows/package-manager/winget/):

```powershell
winget install cccadet.omni-sql
```

A new version usually reaches WinGet within a day. You can also download the
installer or the portable archive from the
[latest release](https://github.com/cccadet/omni-sql/releases/latest) and verify it
against the release's `SHA256SUMS`.

Java (for JDBC) is bundled and the ODBC driver manager is part of Windows; you do not need a database
client. Generic JDBC and ODBC connections still need their database drivers
(see [Database support](DATABASE-SUPPORT.md)).

Linux and macOS are not packaged; you can build the app from source
([Building](BUILDING.md)). macOS installs of v0.28 stay on that version.

## Microsoft Store

Microsoft signs this version, so Windows does not warn about it, and the Store
updates it. It has no beta versions.

It keeps its own connections, tabs and history, apart from an installed or portable
copy. To move your connections to it,
[export them](CONNECTIONS.md#export-and-import) from the other copy; passwords are not
exported. **Uninstalling the Store version deletes its data.**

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
`%LOCALAPPDATA%\Packages\<its package>\LocalState\omni-sql` instead. On Windows:

| Data | Location |
| --- | --- |
| Connections, tabs, history, settings and metadata cache | `%APPDATA%\omni-sql\omni-sql.db` |
| Local DuckDB datasets | `%APPDATA%\omni-sql\analysis` |
| Log (no SQL, data or passwords) | `%APPDATA%\omni-sql\logs` |
| Passwords | Windows Credential Manager (`dev.omnisql`) |

The previous app's folders (`%LOCALAPPDATA%\dev.omnisql`, `%APPDATA%\dev.omnisql`
and `%USERPROFILE%\.local\share\omni-sql`) are only read during that first
import. To report a problem, see [Troubleshooting](TROUBLESHOOTING.md).

The licenses of the libraries inside omni-sql are in
`THIRD-PARTY-LICENSES.txt`, in the program folder.

Copying the program folder to another machine does not move connections or
passwords; export them from the connection menu instead (passwords are not
exported; see [Connections](CONNECTIONS.md#export-and-import)). To remove omni-sql completely, uninstall it (or delete the portable
folder) and delete the locations above.
