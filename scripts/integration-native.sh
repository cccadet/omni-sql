#!/usr/bin/env bash
# Live tests of the native app against the docker/test-dbs fixtures, with
# evidence (versions, commit, logs, results) in artifacts/integration.
# Fixed fixture ports (see docker/test-dbs/README.md): stop other copies first.
set -euo pipefail

artifact_dir="${OMNI_SQL_INTEGRATION_ARTIFACT_DIR:-$PWD/artifacts/integration}"
mkdir -p "$artifact_dir"
compose=(docker compose -p "omni-sql-native-$$" -f docker/test-dbs/docker-compose.yml)
# When the MinIO image cannot be pulled (quay.io answers 401 on some hosts),
# the Moto override serves the same buckets and credentials.
s3_server=minio
if ! "${compose[@]}" pull --quiet minio > /dev/null 2>&1; then
  compose+=(-f docker/test-dbs/docker-compose.s3-moto.yml)
  s3_server=moto
fi

cleanup() {
  "${compose[@]}" logs --no-color > "$artifact_dir/database.log" 2>&1 || true
  "${compose[@]}" down -v > /dev/null 2>&1 || true
}
trap cleanup EXIT

{
  echo "commit: $(git rev-parse HEAD)"
  echo "working tree:"; git status --short
  rustc --version; cargo --version
  java -version 2>&1
  docker --version; docker compose version
  echo "s3 server: $s3_server"
} > "$artifact_dir/run.txt"

"${compose[@]}" up -d --build --wait postgres mysql mariadb mssql oracle h2 mongo minio flight-sql
"${compose[@]}" run --rm mssql-init
"${compose[@]}" run --rm h2-init
"${compose[@]}" run --rm minio-fixtures
for container in $("${compose[@]}" ps -q); do
  docker inspect --format '{{.Name}} image={{.Config.Image}} image_id={{.Image}}' "$container" >> "$artifact_dir/run.txt"
done

# JDBC runs through the jar built from services/jvm-sidecar.
(cd services/jvm-sidecar && ./gradlew --no-daemon jar)

# ODBC needs a driver: on Linux the live test runs only when
# OMNI_SQL_ODBC_CONNECTION is set (CI installs msodbcsql18 and points it at
# the SQL Server fixture), and says so when it is skipped.
# On Windows, --workspace matches `cargo test --workspace` and reuses its build
# cache; the GPUI app is not built on Linux, so CI there names the crates.
case "${OSTYPE:-}" in
  msys*|cygwin*|win32*) packages=(--workspace) ;;
  *) packages=(-p omni-drivers -p omni-engine -p omni-mcp) ;;
esac
OMNI_SQL_LIVE=1 cargo test "${packages[@]}" --tests -- --nocapture 2>&1 \
  | tee "$artifact_dir/cargo-test.log"
grep -E "^test result|skipp" "$artifact_dir/cargo-test.log" > "$artifact_dir/summary.txt" || true
