# Contributing

1. Follow [Development](docs/DEVELOPMENT.md) to install and run the project.
2. Follow crate boundaries and conventions in [CLAUDE.md](CLAUDE.md).
   Preserve validation, error handling and accessibility.
3. At completion, run `cargo clippy --workspace --all-targets` and
   `cargo test --workspace` once (`./gradlew test` in `services/jvm-sidecar` for
   Kotlin). Driver, persistence and protocol changes also need the affected
   [live database test](docs/TESTING.md#database-integration).
4. Follow [Testing](docs/TESTING.md) before pushing completed code or releasing.

Optional hooks (`git config core.hooksPath .githooks`) check staged whitespace at
commit, and run clippy and the tests at push. Check changes to the window in the
running app.
Do not commit credentials, database data, local tool state or generated output.

Found a security problem? Report it privately, as the [security policy](SECURITY.md)
explains, instead of opening an issue.
