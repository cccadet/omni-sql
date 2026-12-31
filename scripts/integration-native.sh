#!/usr/bin/env bash
# Live tests of the native app against the docker/test-dbs fixtures, with
# evidence (versions, commit, logs, results) in artifacts/integration.
# Fixed fixture ports (see docker/test-dbs/README.md): stop other copies first.
#
#   bash scripts/integration-native.sh             # run only
#   bash scripts/integration-native.sh --publish   # and record the result on the commit
#
# --publish needs a clean checkout of a commit that is already on GitHub, and
# `gh` signed in. It sends only summary.md, as a commit comment, and the
# "integration/local" status that a beta tag requires (release.yml); the logs
# stay here.
#
# OMNI_SQL_INTEGRATION_ENGINES: databases of docker-compose.engines.yml, which
# run after the others, one at a time (memory). Empty runs none; --publish
# accepts more than the default ones, not fewer.
set -euo pipefail

publish=0
case "${1:-}" in
  "") ;;
  --publish) publish=1 ;;
  *) echo "usage: $0 [--publish]" >&2; exit 2 ;;
esac
default_engines="clickhouse bigquery snowflake firestore trino cassandra"
read -r -a engines <<< "${OMNI_SQL_INTEGRATION_ENGINES-$default_engines}"

commit=$(git rev-parse HEAD)
require_clean_commit() {
  if [[ -n "$(git status --porcelain)" || "$(git rev-parse HEAD)" != "$commit" ]]; then
    echo "--publish: the checkout must be exactly the commit $commit, without other changes" >&2
    return 1
  fi
}
set_status() { # <state> <description> [url]
  gh api "repos/{owner}/{repo}/statuses/$commit" -f state="$1" -f context=integration/local \
    -f description="$2" -f target_url="${3:-}" --silent
}
if ((publish)); then
  for engine in $default_engines; do
    if [[ " ${engines[*]-} " != *" $engine "* ]]; then
      echo "--publish: OMNI_SQL_INTEGRATION_ENGINES leaves out $engine" >&2
      exit 1
    fi
  done
  require_clean_commit
  if ! gh api "repos/{owner}/{repo}/commits/$commit" --silent; then
    echo "--publish: $commit is not on GitHub; push it first" >&2
    exit 1
  fi
  # Replaces an earlier result, so a run that stops halfway approves nothing.
  set_status pending "running, or stopped before the end"
fi

artifact_dir="${OMNI_SQL_INTEGRATION_ARTIFACT_DIR:-$PWD/artifacts/integration}"
mkdir -p "$artifact_dir"
for log in database.log cargo-test.log summary.txt summary.md; do : > "$artifact_dir/$log"; done
compose=(docker compose -p "omni-sql-native-$$" -f docker/test-dbs/docker-compose.yml)
engine_compose=(docker compose -p "omni-sql-native-engines-$$" -f docker/test-dbs/docker-compose.engines.yml)

# Keeps the logs, then removes the containers, volumes and the images built for
# this run (their names carry its project, so no other run reuses them).
stop() {
  "$@" logs --no-color >> "$artifact_dir/database.log" 2>&1 || true
  "$@" down -v --rmi local > /dev/null 2>&1 || true
}
running=()
cleanup() {
  if ((${#running[@]})); then stop "${running[@]}"; fi
}
trap cleanup EXIT

# When the MinIO image cannot be pulled (quay.io answers 401 on some hosts),
# the Moto override serves the same buckets and credentials.
s3_server=minio
if ! "${compose[@]}" pull --quiet minio > /dev/null 2>&1; then
  compose+=(-f docker/test-dbs/docker-compose.s3-moto.yml)
  s3_server=moto
fi

{
  echo "commit: $commit"
  echo "working tree:"; git status --short
  rustc --version; cargo --version
  java -version 2>&1
  docker --version; docker compose version
  echo "s3 server: $s3_server"
} > "$artifact_dir/run.txt"

# ODBC needs a driver: on Linux the live test runs only when
# OMNI_SQL_ODBC_CONNECTION is set (CI installs msodbcsql18 and points it at
# the SQL Server fixture), and says so when it is skipped.
# On Windows, --workspace matches `cargo test --workspace` and reuses its build
# cache; the GPUI app is not built on Linux, so CI there names the crates.
case "${OSTYPE:-}" in
  msys*|cygwin*|win32*) packages=(--workspace) ;;
  *) packages=(-p omni-drivers -p omni-engine -p omni-mcp) ;;
esac
# Compile before the databases start, so the two do not compete for memory.
# JDBC runs through the jar built from services/jvm-sidecar.
(cd services/jvm-sidecar && ./gradlew --no-daemon jar)
cargo test "${packages[@]}" --tests --no-run

record_images() {
  local container
  for container in $("${running[@]}" ps -q); do
    docker inspect --format '{{.Name}} image={{.Config.Image}} image_id={{.Image}}' "$container" >> "$artifact_dir/run.txt"
  done
}

fixtures=(postgres mysql mariadb mssql oracle h2 mongo minio flight-sql)
running=("${compose[@]}")
"${compose[@]}" up -d --build --wait "${fixtures[@]}"
"${compose[@]}" run --rm mssql-init
"${compose[@]}" run --rm h2-init
"${compose[@]}" run --rm minio-fixtures
record_images

failed=()
OMNI_SQL_LIVE=1 cargo test "${packages[@]}" --tests --no-fail-fast -- --nocapture 2>&1 \
  | tee "$artifact_dir/cargo-test.log" || failed+=("main set")
stop "${running[@]}"
running=()

# These images have no health check; the others are ready when `--wait` returns.
engine_ready() {
  local url body
  case "$1" in
    trino) url=http://127.0.0.1:8085/v1/info ;;
    bigquery) url=http://127.0.0.1:9050/ ;;
    snowflake) url=http://127.0.0.1:8086/ ;;
    firestore) url=http://127.0.0.1:8087/ ;;
    *) return 0 ;;
  esac
  for _ in $(seq 1 90); do
    if body=$(curl -s --max-time 5 "$url") && [[ "$1" != trino || "$body" == *'"starting":false'* ]]; then return 0; fi
    sleep 2
  done
  echo "$1 did not start" >&2
  return 1
}

run_engine() {
  "${running[@]}" up -d --wait "$1" || return 1
  engine_ready "$1" || return 1
  record_images
  OMNI_SQL_LIVE=1 OMNI_SQL_LIVE_ENGINES="$1" cargo test "${packages[@]}" --test live --no-fail-fast -- --nocapture "::$1" 2>&1 \
    | tee "$artifact_dir/engine.log" || return 1
  # A renamed test would otherwise pass by running nothing.
  grep -aqE '^test result: ok\. [1-9]' "$artifact_dir/engine.log"
}
for engine in ${engines[@]+"${engines[@]}"}; do
  : > "$artifact_dir/engine.log"
  running=("${engine_compose[@]}" --profile "$engine")
  run_engine "$engine" || failed+=("$engine")
  cat "$artifact_dir/engine.log" >> "$artifact_dir/cargo-test.log"
  stop "${running[@]}"
  running=()
done

grep -aE '^test result:|SKIPPED' "$artifact_dir/cargo-test.log" > "$artifact_dir/summary.txt" || true
counts=$(awk '/^test result:/ {p += $4; f += $6; i += $8} END {printf "%d passed, %d failed, %d ignored", p, f, i}' "$artifact_dir/summary.txt")
state=success
if ((${#failed[@]})); then state=failure; fi
{
  echo "### Database integration: $state"
  echo
  echo "- Commit: $commit"
  echo "- Tests: $counts"
  echo "- Databases: ${fixtures[*]} (S3 server: $s3_server)"
  if ((${#engines[@]})); then echo "- One at a time: ${engines[*]}"; fi
  if ((${#failed[@]})); then echo "- Failed: ${failed[*]}"; fi
  grep -a SKIPPED "$artifact_dir/summary.txt" | sort -u | sed 's/^/- /' || true
  echo "- Tools: $(rustc --version); $(docker --version)"
} > "$artifact_dir/summary.md"
cat "$artifact_dir/summary.md"

if ((publish)); then
  # Something edited meanwhile would have been tested in place of the commit.
  require_clean_commit
  url=$(gh api "repos/{owner}/{repo}/commits/$commit/comments" -F body=@"$artifact_dir/summary.md" --jq .html_url)
  set_status "$state" "$counts" "$url"
  echo "published: $url"
fi
[[ "$state" == success ]]
