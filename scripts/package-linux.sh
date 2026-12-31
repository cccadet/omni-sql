#!/usr/bin/env bash
# Builds omni-sql for Linux x64 and packages it as a .deb with DuckDB, the JDBC
# sidecar jar and the pinned Temurin JRE inside.
#
#   ./scripts/package-linux.sh 1.0.0
#
# Output: target/package/out/omni-sql_<version>_amd64.deb. It runs on systems
# with the glibc of the one that builds it or a later one: use Ubuntu 22.04.
# Needs Rust, Java 21 (for the jar), PowerShell (for the license list), jq and
# the libraries in docs/BUILDING.md.
set -euo pipefail
version="${1:?usage: $0 <version>}"
root="$(cd "$(dirname "$0")/.." && pwd -P)"; cd "$root"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-beta\.[0-9]+)?$ ]] || { echo "version must be X.Y.Z or X.Y.Z-beta.N (got $version)" >&2; exit 1; }
cargo_version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)
[[ "$cargo_version" == "$version" ]] || { echo "Cargo.toml has version $cargo_version, not $version: the app would report the wrong version" >&2; exit 1; }

work="$root/target/package"; cache="$work/cache"; out="$work/out"; stage="$work/deb"
app="$stage/usr/lib/omni-sql"; doc="$stage/usr/share/doc/omni-sql"
rm -rf "$out" "$stage"; mkdir -p "$cache" "$out" "$app/runtime" "$doc" "$stage/DEBIAN" "$stage/usr/bin" "$stage/usr/share/applications" "$stage/usr/share/icons/hicolor/scalable/apps"

# ── the app, which looks for DuckDB's official library beside itself
cargo rustc --release --locked -p omni-sql-app --bin omni-sql --message-format=json-render-diagnostics -- -C 'link-arg=-Wl,-rpath,$ORIGIN' > "$work/build.json"
install -m 755 "${CARGO_TARGET_DIR:-$root/target}/release/omni-sql" "$app/omni-sql"
strip --strip-unneeded "$app/omni-sql"
duckdb="$(jq -r 'select(.reason == "build-script-executed" and (.package_id | contains("libduckdb-sys"))) | .out_dir' "$work/build.json" | tail -n1)/libduckdb.so"
install -m 644 "$(realpath "$duckdb")" "$app/libduckdb.so"
ln -s ../lib/omni-sql/omni-sql "$stage/usr/bin/omni-sql"
install -m 644 distribution/linux/omni-sql.desktop "$stage/usr/share/applications/"
install -m 644 apps/omni-sql/assets/omni-sql.svg "$stage/usr/share/icons/hicolor/scalable/apps/"
install -m 644 LICENSE "$doc/copyright"
pwsh -NoProfile -File scripts/third-party-licenses.ps1 -Out "$app/THIRD-PARTY-LICENSES.txt" -Target x86_64-unknown-linux-gnu

# ── JDBC sidecar
(cd services/jvm-sidecar && bash ./gradlew --no-daemon -q jar)
jars=(services/jvm-sidecar/build/libs/omni-sql-sidecar*.jar)
[[ ${#jars[@]} -eq 1 && -f "${jars[0]}" ]] || { echo "expected one sidecar jar, found ${jars[*]}" >&2; exit 1; }
install -m 644 "${jars[0]}" "$app/omni-sql-sidecar.jar"

# ── JRE: pinned download, checked, without distrusted roots
url=$(jq -er .jre.url distribution/linux/dependencies.json); sha=$(jq -er .jre.sha256 distribution/linux/dependencies.json)
archive="$cache/$(basename "$url")"
echo "$sha  $archive" | sha256sum --check --status 2>/dev/null || curl --fail --silent --show-error --location --retry 3 --output "$archive" "$url"
echo "$sha  $archive" | sha256sum --check --status || { rm -f "$archive"; echo "SHA-256 mismatch for $url" >&2; exit 1; }
jre="$app/runtime/jre"; mkdir -p "$jre"; tar -xzf "$archive" -C "$jre" --strip-components 1 --no-same-owner
# The roots that scripts/package-windows.ps1 removes, for the same reason.
distrusted() {
  "$jre/bin/keytool" -J-Duser.language=en -list -v -cacerts -storepass changeit 2>/dev/null \
    | awk '/^Alias name: /{alias=substr($0,13)} /^Owner: /{owner=substr($0,8); if (owner ~ /(^|[ ,])O=eMudhra/ || owner ~ /^CN=AAA Certificate Services, O=Comodo CA Limited/) print alias}'
}
[[ $("$jre/bin/keytool" -J-Duser.language=en -list -cacerts -storepass changeit 2>/dev/null | grep -c trustedCertEntry) -gt 50 ]] || { echo "cannot read the JRE's roots" >&2; exit 1; }
chmod u+w "$jre/lib/security/cacerts"
while IFS= read -r alias; do
  [[ -n "$alias" ]] || continue
  "$jre/bin/keytool" -J-Duser.language=en -delete -alias "$alias" -cacerts -storepass changeit 2>/dev/null
  echo "removed distrusted JRE root: $alias"
done <<< "$(distrusted)"
[[ -z "$(distrusted)" ]] || { echo "distrusted roots remain in the bundled JRE" >&2; exit 1; }

# ── what the system must have: the linked libraries, and those opened at run time
mkdir -p "$work/shlibs/debian"; : > "$work/shlibs/debian/control"
linked=$(cd "$work/shlibs" && dpkg-shlibdeps -O --ignore-missing-info -l"$app" -e"$app/omni-sql" -e"$app/libduckdb.so" 2> "$work/shlibs.log" | sed 's/^shlibs:Depends=//')
[[ -n "$linked" ]] || { cat "$work/shlibs.log" >&2; exit 1; }
chmod -R u+rwX,go+rX,go-w "$stage"
cat > "$stage/DEBIAN/control" <<CONTROL
Package: omni-sql
Version: ${version/-/\~}
Architecture: amd64
Maintainer: omni-sql <noreply@github.com>
Section: database
Priority: optional
Homepage: https://github.com/cccadet/omni-sql
Installed-Size: $(du -sk "$stage/usr" | cut -f1)
Depends: $linked, ca-certificates, libvulkan1, libwayland-client0, fonts-dejavu-core | fonts-freefont-ttf | fonts-liberation
Recommends: mesa-vulkan-drivers | vulkan-icd, xdg-desktop-portal, gnome-keyring | kwalletmanager
Description: multi-database SQL IDE with local analysis
 Connects to PostgreSQL, MySQL, SQL Server, Oracle, SQLite, MongoDB and other
 databases, completes SQL while you type, and joins results and files in a
 local DuckDB.
CONTROL
deb="$out/omni-sql_${version}_amd64.deb"
dpkg-deb --build --root-owner-group "$stage" "$deb" > /dev/null
dpkg-deb --field "$deb" Depends; ls -lh "$out"
