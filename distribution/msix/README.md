# Microsoft Store package

The Store version is the same app in an MSIX package. Microsoft signs it, so
Windows shows no "unknown publisher" warning, and the Store updates it. The
installer, the portable copy and WinGet stay as they are, unsigned.

`scripts/package-msix.ps1` builds it from the files that
`scripts/package-windows.ps1` staged; `scripts/test-msix.ps1` installs a copy signed
with a test certificate, checks it and removes it. The release workflow runs both
and keeps the package in its `store-package` artifact. It is not a release asset:
Windows does not install it before Microsoft signs it.

## What differs in this version

- **Updates:** the app does not check GitHub, and Settings has no beta option.
- **Data:** in the package's folder,
  `%LOCALAPPDATA%\Packages\<package family>\LocalState\omni-sql`, not
  `%APPDATA%\omni-sql` (`crates/omni-core/src/paths.rs` says why). So it does not
  share connections with an installed or portable copy, and Windows deletes them
  when the app is uninstalled. Passwords stay in Windows Credential Manager,
  under `dev.omnisql.store` instead of `dev.omnisql`.
- **Import:** when there is an installed or portable copy, the first start offers
  to import its data (`crates/omni-store/src/installed.rs`); the ☰ menu has it
  later. `omni-sql import-installed` does the same without the window, for the
  package test: the next start finishes it.
- **MCP clients:** the command is
  `%LOCALAPPDATA%\Microsoft\WindowsApps\omni-sql.exe`, an alias that stays the same
  after an update.
- **Version:** the Store refuses a version that starts with 0, so 0.31.0 is
  1.31.0.0 there, and 1.0.0 will be 2.0.0.0. The app shows its own version.

## First submission

1. Create an individual developer account, which is free, at
   <https://storedeveloper.microsoft.com>. It asks for an identity document and a
   selfie.
2. In [Partner Center](https://partner.microsoft.com/dashboard/apps-and-games/overview),
   create an MSIX app and reserve the name `omni-sql`.
3. Copy the values of **Product identity** to `store.json`. They are public, since
   every package has them:

   | Partner Center | `store.json` |
   | --- | --- |
   | Package/Identity/Name | `identityName` |
   | Package/Identity/Publisher (`CN=…`) | `publisher` |
   | Package/Properties/PublisherDisplayName | `publisherDisplayName` |
   | Store ID | `storeId` |

   While they are empty the package has a test identity, which the Store refuses.
4. Release a stable version. Download `store-package` from its run of the release
   workflow, and upload the `.msix` in the submission.
5. Fill in the listing. The privacy policy is
   <https://cccadet.github.io/omni-sql/docs/reference/code-signing-policy/>.
   Partner Center asks why the package needs `runFullTrust`:

   > omni-sql is a desktop (Win32) application. It connects to databases with native
   > drivers, reads and writes the files that the user chooses, and starts the bundled
   > Java runtime for JDBC connections.

## Next versions

Upload the package of each stable release in a new submission. Betas do not go to
the Store.
