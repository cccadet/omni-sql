# Code signing policy

Free code signing provided by [SignPath.io](https://about.signpath.io),
certificate by [SignPath Foundation](https://signpath.org).

> **Status:** omni-sql is applying to SignPath Foundation. Releases published so
> far are not code-signed. Until they are, check a download against the
> `SHA256SUMS` file of its [release](https://github.com/cccadet/omni-sql/releases).

## What is signed

The Windows files built from this repository: `omni-sql.exe` and the installer.
Third-party files in the package, such as the Eclipse Temurin Java runtime, are
not signed by this project.

Releases are built by [GitHub Actions](https://github.com/cccadet/omni-sql/actions/workflows/release.yml)
from a public tag, after the linting and tests of that commit pass. Files built
on a developer's computer are never signed. Each release is approved by hand
before it is signed.

## Team roles

- Committers and reviewers: [Cristian Carlos dos Santos](https://github.com/cccadet)
- Approvers: [Cristian Carlos dos Santos](https://github.com/cccadet)

A reviewer checks every change proposed by someone outside this list before it
is merged. Everyone listed uses multi-factor authentication on GitHub and
SignPath.

## Privacy policy

omni-sql has no account, telemetry or advertising, and the project does not
receive your SQL, results, connections or passwords. They stay on your computer
and go only to the databases and services you connect to.

The app contacts other systems in these cases:

- **Updates:** the Microsoft Store updates its own version, which makes no checks.
  Every other copy asks GitHub for the latest version shortly after
  it starts and every 6 hours. The request carries the app's version and, like
  any web request, your IP address. An update is downloaded only when you choose
  it. To turn the check off, set the environment variable
  `OMNI_SQL_UPDATE_CHECK=0`. See
  [GitHub's privacy statement](https://docs.github.com/site-policy/privacy-policies/github-general-privacy-statement).
- **DuckDB extensions:** S3, Delta, Iceberg, DuckLake and MongoDB's SQL mode may
  download an extension from DuckDB's servers the first time you use them. See
  [DuckDB Foundation's privacy policy](https://duckdb.org/foundation/privacy).
- **Your connections:** the app connects to the databases and cloud services you
  set up. Their own privacy policies apply.
- **AI clients:** a client you connect through [MCP](MCP.md) can read what you
  allow it to, and may send that to its provider.

The [log file](TROUBLESHOOTING.md#the-app-closes-by-itself-or-does-not-open)
stays on your computer unless you send it.

## Uninstalling

Remove omni-sql in **Windows Settings → Apps**. For the portable copy, delete its
folder; on macOS, delete the app. [Where data is stored](INSTALL.md#where-data-is-stored) lists the files
the app keeps.

## Report a problem

If a signed file looks wrong, [open an issue](https://github.com/cccadet/omni-sql/issues/new/choose)
or write to SignPath at <support@signpath.io>.
