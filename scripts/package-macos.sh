#!/usr/bin/env bash
# Builds omni-sql for this Mac's processor and packages it: a disk image with
# omni-sql.app, the JDBC sidecar jar, the pinned Temurin JRE, DuckDB and
# unixODBC inside.
#
#   ./scripts/package-macos.sh 0.31.0
#
# Output: target/package/out/omni-sql_<version>_<aarch64|x64>.dmg. The app has
# an ad hoc signature, which Apple silicon requires; it is not signed with an
# Apple certificate nor notarized. Needs Rust, Xcode's command line tools,
# Java 21 (for the jar), PowerShell (for the license list) and jq.
set -euo pipefail
version="${1:?usage: $0 <version>}"
root="$(cd "$(dirname "$0")/.." && pwd -P)"
cd "$root"
[[ "$(uname -s)" == Darwin ]] || { echo "this script packages on macOS only" >&2; exit 1; }
[[ "$version" =~ ^([0-9]+\.[0-9]+\.[0-9]+)(-beta\.([0-9]+))?$ ]] || { echo "version must be X.Y.Z or X.Y.Z-beta.N (got $version)" >&2; exit 1; }
core="${BASH_REMATCH[1]}"; beta="${BASH_REMATCH[3]:-}"
cargo_version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)
[[ "$cargo_version" == "$version" ]] || { echo "Cargo.toml has version $cargo_version, not $version: the app would report the wrong version" >&2; exit 1; }

arch="$(uname -m)"
case "$arch" in
  arm64) suffix=aarch64; target=aarch64-apple-darwin; brew_etc=/opt/homebrew/etc ;;
  x86_64) suffix=x64; target=x86_64-apple-darwin; brew_etc=/usr/local/etc ;;
  *) echo "unsupported processor: $arch" >&2; exit 1 ;;
esac
# As LSMinimumSystemVersion in Info.plist.
export MACOSX_DEPLOYMENT_TARGET=12.0

work="$root/target/package"; cache="$work/cache"; out="$work/out"; stage="$work/dmg"
app="$stage/omni-sql.app"; contents="$app/Contents"
rm -rf "$out" "$stage"
mkdir -p "$cache" "$out" "$contents/MacOS" "$contents/Frameworks" "$contents/Resources/runtime"

fetch() { # <jq path in dependencies.json> → prints the checked file
  local url sha file
  url=$(jq -er "$1.url" distribution/macos/dependencies.json); sha=$(jq -er "$1.sha256" distribution/macos/dependencies.json)
  file="$cache/$(basename "$url")"
  if ! echo "$sha  $file" | shasum -a 256 --check --status 2>/dev/null; then
    curl --fail --silent --show-error --location --retry 3 --output "$file" "$url"
    echo "$sha  $file" | shasum -a 256 --check --status || { rm -f "$file"; echo "SHA-256 mismatch for $url" >&2; return 1; }
  fi
  echo "$file"
}

# ── unixODBC, for generic ODBC connections. Built here because Homebrew's only
# runs on the macOS it was built on. It reads the drivers registered in
# Homebrew's odbcinst.ini, where they are usually installed.
odbc="$work/unixodbc-$arch"
odbc_archive=$(fetch .unixodbc)
if [[ ! -f "$odbc/lib/libodbc.2.dylib" ]]; then
  rm -rf "$work/unixodbc-src" "$odbc"; mkdir -p "$work/unixodbc-src"
  tar -xzf "$odbc_archive" -C "$work/unixodbc-src" --strip-components 1
  (cd "$work/unixodbc-src" && ./configure --prefix="$odbc" --sysconfdir="$brew_etc" --with-included-ltdl --disable-static --enable-gui=no --quiet && make -j3 && make install) > "$work/unixodbc.log" 2>&1 \
    || { tail -40 "$work/unixodbc.log" >&2; exit 1; }
fi

# ── the app, with DuckDB's official library beside it
LIBRARY_PATH="$odbc/lib" cargo build --release --locked -p omni-sql-app --message-format=json-render-diagnostics > "$work/build.json"
release="${CARGO_TARGET_DIR:-$root/target}/release"
cp "$release/omni-sql" "$contents/MacOS/omni-sql"
# The one this build linked: a cache may hold those of earlier versions.
duckdb="$(jq -r 'select(.reason == "build-script-executed" and (.package_id | contains("libduckdb-sys"))) | .out_dir' "$work/build.json" | tail -n1)/libduckdb.dylib"
[[ -f "$duckdb" ]] || { echo "$duckdb not found" >&2; exit 1; }
cp -L "$duckdb" "$contents/Frameworks/libduckdb.dylib"
cp -L "$odbc/lib/libodbc.2.dylib" "$contents/Frameworks/libodbc.2.dylib"
chmod u+w "$contents"/Frameworks/*.dylib
# Every library is looked up inside the app, whatever path it was built with.
for lib in libduckdb.dylib libodbc.2.dylib; do
  install_name_tool -id "@rpath/$lib" "$contents/Frameworks/$lib"
  used=$(otool -L "$contents/MacOS/omni-sql" | awk -v lib="/$lib" 'index($1, lib) == length($1) - length(lib) + 1 { print $1 }')
  [[ -n "$used" ]] || { echo "omni-sql does not use $lib" >&2; otool -L "$contents/MacOS/omni-sql" >&2; exit 1; }
  install_name_tool -change "$used" "@executable_path/../Frameworks/$lib" "$contents/MacOS/omni-sql"
done

sed -e "s/@VERSION@/$core/" -e "s/@BUILD@/$core${beta:+.$beta}/" distribution/macos/Info.plist > "$contents/Info.plist"
plutil -lint "$contents/Info.plist"
cp distribution/macos/omni-sql.icns "$contents/Resources/omni-sql.icns"
cp LICENSE "$contents/Resources/LICENSE.txt"
cp "$work/unixodbc-src/COPYING" "$contents/Resources/unixODBC-LICENSE.txt" 2>/dev/null || tar -xOzf "$odbc_archive" --include '*/COPYING' > "$contents/Resources/unixODBC-LICENSE.txt"
pwsh -NoProfile -File scripts/third-party-licenses.ps1 -Out "$contents/Resources/THIRD-PARTY-LICENSES.txt" -Target "$target"

# ── JDBC sidecar
(cd services/jvm-sidecar && bash ./gradlew --no-daemon -q jar)
jars=(services/jvm-sidecar/build/libs/omni-sql-sidecar*.jar)
[[ ${#jars[@]} -eq 1 && -f "${jars[0]}" ]] || { echo "expected one sidecar jar, found ${jars[*]}" >&2; exit 1; }
cp "${jars[0]}" "$contents/Resources/omni-sql-sidecar.jar"

# ── JRE: pinned download, checked, without distrusted roots
jre_archive=$(fetch ".jre.$arch")
rm -rf "$work/jre-extract"; mkdir -p "$work/jre-extract"
tar -xzf "$jre_archive" -C "$work/jre-extract"
jre="$contents/Resources/runtime/jre"
mv "$work"/jre-extract/*/Contents/Home "$jre"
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

# ── signature: libraries first, then the app, which seals the rest. The JRE's
# files keep Adoptium's.
codesign --force --sign - "$contents"/Frameworks/*.dylib
codesign --force --sign - "$app"
codesign --verify --deep --strict "$app"

ln -s /Applications "$stage/Applications"
dmg="$out/omni-sql_${version}_${suffix}.dmg"
hdiutil create -volname "omni-sql $version" -srcfolder "$stage" -fs HFS+ -format UDZO -ov -quiet "$dmg"
ls -lh "$out"
