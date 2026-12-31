#!/usr/bin/env bash
# Installs omni-sql from its disk image into a temporary folder, as a user
# would, and checks that it needs nothing else from this Mac: signature,
# libraries, JRE, the window and MCP. The app's data goes to that folder too.
#
#   ./scripts/test-macos-app.sh target/package/out/omni-sql_0.31.0_aarch64.dmg 0.31.0 [screenshot.png]
set -euo pipefail
dmg="$1"; version="$2"; screenshot="${3:-}"
work="$(cd "$(mktemp -d "${TMPDIR:-/tmp}/omni-macos.XXXXXX")" && pwd -P)"
pid=""
cleanup() {
  if [[ -n "$pid" ]]; then kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; fi
  hdiutil detach "$work/mount" -quiet 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT
ok() { echo "ok: $1"; }
fail() { echo "FAILED: $1" >&2; if [[ -f "$work/app.log" ]]; then cat "$work/app.log" >&2; fi; exit 1; }

hdiutil attach "$dmg" -readonly -nobrowse -mountpoint "$work/mount" -quiet
[[ "$(readlink "$work/mount/Applications")" == /Applications ]] || fail "the disk image has a link to Applications"
# A space in the path, and away from the build's folders.
app="$work/Installed App/omni-sql.app"; mkdir -p "$work/Installed App"
ditto "$work/mount/omni-sql.app" "$app"
hdiutil detach "$work/mount" -quiet
codesign --verify --deep --strict "$app" || fail "signature"
ok "signature is whole"
[[ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$app/Contents/Info.plist")" == "${version%%-*}" ]] || fail "version in Info.plist"
for file in omni-sql-sidecar.jar LICENSE.txt THIRD-PARTY-LICENSES.txt unixODBC-LICENSE.txt omni-sql.icns; do
  [[ -s "$app/Contents/Resources/$file" ]] || fail "$file is missing"
done
ok "files and version"

exe="$app/Contents/MacOS/omni-sql"
for binary in "$exe" "$app"/Contents/Frameworks/*.dylib; do
  # Indented lines only: a library for both processors has a heading for each.
  outside=$(otool -L "$binary" | awk '/^[[:space:]]/ {print $1}' | grep -v -E '^(/usr/lib/|/System/Library/|@executable_path/|@rpath/)' || true)
  [[ -z "$outside" ]] || fail "$(basename "$binary") needs $outside"
  minimum=$(vtool -show-build "$binary" | awk '$1 == "minos" || $1 == "version" {print $2; exit}')
  [[ "${minimum%%.*}" -le 12 ]] || fail "$(basename "$binary") needs macOS $minimum"
done
ok "no library from outside the app, macOS 12 or later"
PATH=/usr/bin:/bin "$app/Contents/Resources/runtime/jre/bin/java" -version || fail "the bundled JRE runs"

export OMNI_SQL_DB="$work/omni-sql.db" OMNI_SQL_ANALYSIS_DB="$work/local.duckdb" OMNI_SQL_DEV_KEYRING_FILE="$work/keyring.json" \
  OMNI_SQL_METADATA_DB="$work/none.db" OMNI_SQL_LEGACY_LOCAL_STORAGE="$work/none" OMNI_SQL_LEGACY_ANALYSIS_DB="$work/none.duckdb" \
  OMNI_SQL_MCP_ENDPOINT="$work/mcp.json" OMNI_SQL_MCP_SKILLS="$work/skills" OMNI_SQL_UPDATE_CHECK=0
unset JAVA_HOME DYLD_LIBRARY_PATH
if "$exe" mcp < /dev/null 2> "$work/closed.txt"; then fail "omni-sql mcp without the app"; fi
grep -q "omni-sql mcp:" "$work/closed.txt" || fail "omni-sql mcp says the app is closed: $(cat "$work/closed.txt")"
ok "omni-sql mcp says when the app is closed"

"$exe" > "$work/app.log" 2>&1 & pid=$!
for ((i = 0; i < 60; i++)); do
  [[ -s "$work/mcp.json" ]] && break
  kill -0 "$pid" 2>/dev/null || fail "the app closed while starting"
  sleep 1
done
[[ -s "$work/mcp.json" ]] || fail "the app did not start in a minute"
sleep 5
if [[ -n "$screenshot" ]]; then screencapture -x "$screenshot" || echo "no screenshot"; fi
# The system's list of windows on screen.
cat > "$work/windows.swift" <<'SWIFT'
import CoreGraphics
let pid = Int(CommandLine.arguments.last!)!
let all = CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as? [[String: Any]] ?? []
for w in all where w[kCGWindowOwnerPID as String] as? Int == pid && w[kCGWindowLayer as String] as? Int == 0 {
    let b = w[kCGWindowBounds as String] as! [String: Double]
    if b["Width"]! >= 800 && b["Height"]! >= 500 { print("\(b["Width"]!)x\(b["Height"]!)") }
}
SWIFT
windows=$(swift "$work/windows.swift" "$pid") || fail "cannot list the windows"
[[ -n "$windows" ]] || fail "the app has no window on screen"
ok "window on screen: $windows"

# The bridge reaches the running app. Its answer comes before stdin closes.
reply=$( (printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}'; sleep 3) | "$exe" mcp 2>> "$work/app.log" | head -n1) || true
grep -q '"serverInfo"' <<< "$reply" || fail "MCP answers through the bridge (got: $reply)"
ok "MCP answers"
kill -0 "$pid" 2>/dev/null || fail "the app closed by itself"
[[ -s "$work/omni-sql.db" ]] || fail "the app wrote its database"
echo "macOS app test passed"
