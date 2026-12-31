#!/usr/bin/env bash
# Installs omni-sql's .deb on a throwaway Debian or Ubuntu, as root, and checks
# that it needs nothing else: libraries, JRE, the window on X11 and on Wayland,
# MCP, and removal. With a previous package, it is installed first.
#
#   docker run --rm -v "$PWD:/src" -w /src ubuntu:24.04 \
#     bash scripts/test-linux-package.sh target/package/out/omni-sql_1.0.0_amd64.deb 1.0.0 shots [previous.deb]
set -euo pipefail
ok() { echo "ok: $1"; }
fail() { echo "FAILED: $1" >&2; exit 1; }

# ── the part that runs as an ordinary user: <x11|wayland> <folder for logs and screenshots>
if [[ "${1:-}" == --window ]]; then
  kind="$2"; out="$3"; work="$(mktemp -d)"; pids=()
  trap 'kill "${pids[@]}" 2>/dev/null || true' EXIT
  crash() { tail -40 "$out/$kind.log" >&2; fail "$kind: $1"; }
  export OMNI_SQL_DB="$work/omni-sql.db" OMNI_SQL_ANALYSIS_DB="$work/local.duckdb" OMNI_SQL_DEV_KEYRING_FILE="$work/keyring.json" \
    OMNI_SQL_METADATA_DB="$work/none.db" OMNI_SQL_LEGACY_LOCAL_STORAGE="$work/none" OMNI_SQL_LEGACY_ANALYSIS_DB="$work/none.duckdb" \
    OMNI_SQL_MCP_ENDPOINT="$work/mcp.json" OMNI_SQL_MCP_SKILLS="$work/skills" OMNI_SQL_UPDATE_CHECK=0
  export XDG_RUNTIME_DIR="$work/run"; mkdir -m 700 "$XDG_RUNTIME_DIR"
  if omni-sql mcp < /dev/null 2> "$work/closed.txt"; then fail "omni-sql mcp without the app"; fi
  grep -q "omni-sql mcp:" "$work/closed.txt" || fail "omni-sql mcp says the app is closed: $(cat "$work/closed.txt")"
  if [[ "$kind" == x11 ]]; then
    # Without a graphics card, the Mesa of Ubuntu 22.04 and Debian 12 draws nothing
    # in the window with transparency that the app asks X11 for (it sends images
    # of 24 bits to a window of 32), so X11 has no transparency there.
    options=(); if dpkg --compare-versions "$(dpkg-query -W -f '${Version}' mesa-vulkan-drivers)" lt 24; then options=(-extension Composite); fi
    Xvfb :77 -screen 0 1440x900x24 "${options[@]}" > "$out/xvfb.log" 2>&1 & pids+=($!)
    sleep 2; export DISPLAY=:77
    openbox > /dev/null 2>&1 & pids+=($!)
  else
    printf 'output HEADLESS-1 resolution 1440x900\nseat seat0 fallback true\n' > "$work/sway"
    WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman sway -c "$work/sway" > "$out/sway.log" 2>&1 & pids+=($!)
    for ((i = 0; i < 20; i++)); do compgen -G "$XDG_RUNTIME_DIR/wayland-?" > /dev/null && break; sleep 0.5; done
    WAYLAND_DISPLAY="$(basename "$(compgen -G "$XDG_RUNTIME_DIR/wayland-?" | head -n1)")"; export WAYLAND_DISPLAY
    SWAYSOCK="$(compgen -G "$XDG_RUNTIME_DIR/sway-ipc*" | head -n1)"; export SWAYSOCK
  fi
  omni-sql > "$out/$kind.log" 2>&1 & app=$!; pids+=("$app")
  for ((i = 0; i < 60; i++)); do
    [[ -s "$work/mcp.json" ]] && break
    kill -0 "$app" 2>/dev/null || crash "the app closed while starting"
    sleep 1
  done
  [[ -s "$work/mcp.json" ]] || crash "the app did not start in a minute"
  sleep 5
  # The desktop finds the app's name and icon by this identity.
  if [[ "$kind" == x11 ]]; then
    window="$(xdotool search --onlyvisible --class '^omni-sql$' | head -n1)" || true
    [[ -n "$window" ]] || { xwininfo -root -tree >&2; crash "no window of class omni-sql"; }
    import -window root "$out/x11.png"
  else
    swaymsg -t get_tree | grep -q '"app_id": "omni-sql"' || crash "no window with app_id omni-sql"
    grim "$out/wayland.png"
  fi
  # Away from the title bar, which the window manager may draw.
  colors="$(convert "$out/$kind.png" -gravity center -crop 80%x80%+0+0 +repage -format %k info:)"
  (( colors > 50 )) || crash "the window looks empty ($colors colors)"
  reply=$( (printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}'; sleep 3) | omni-sql mcp 2>> "$out/$kind.log" | head -n1) || true
  grep -q '"serverInfo"' <<< "$reply" || crash "MCP answers through the bridge (got: $reply)"
  kill -0 "$app" 2>/dev/null || crash "the app closed by itself"
  [[ -s "$work/omni-sql.db" ]] || crash "the app wrote its database"
  ok "$kind: window on screen, MCP answers"
  exit 0
fi

deb="$(realpath "$1")"; version="$2"; mkdir -p "$3"; out="$(realpath "$3")"; previous="${4:+$(realpath "$4")}"
[[ $EUID -eq 0 ]] || fail "run it as root on a throwaway system"
export DEBIAN_FRONTEND=noninteractive
apt() { apt-get install -y -q "$@" > "$out/apt.log" 2>&1 || { tail -30 "$out/apt.log" >&2; fail "apt-get install $*"; }; }
apt-get update -q > /dev/null
if [[ -n "$previous" ]]; then apt "$previous"; ok "previous version $(dpkg-query -W -f '${Version}' omni-sql)"; fi
apt "$deb"
[[ "$(dpkg-query -W -f '${Version}' omni-sql)" == "${version/-/\~}" ]] || fail "installed version"
ok "installed on $(. /etc/os-release; echo "$PRETTY_NAME") with its own dependencies"
app=/usr/lib/omni-sql
[[ ! -e /usr/bin/app && ! -e $app/resources ]] || fail "files of the previous app remain"
for file in $app/libduckdb.so $app/omni-sql-sidecar.jar /usr/share/doc/omni-sql/copyright $app/THIRD-PARTY-LICENSES.txt \
  /usr/share/applications/omni-sql.desktop /usr/share/icons/hicolor/scalable/apps/omni-sql.svg /etc/ssl/certs/ca-certificates.crt; do
  [[ -s "$file" ]] || fail "$file is missing"
done
missing="$(ldd $app/omni-sql $app/libduckdb.so | grep 'not found' || true)"
[[ -z "$missing" ]] || fail "libraries: $missing"
$app/runtime/jre/bin/java -version 2>&1 | head -n1 || fail "the bundled JRE runs"
ok "files, libraries and JRE"

apt --no-install-recommends xvfb openbox xdotool x11-utils imagemagick sway grim mesa-vulkan-drivers desktop-file-utils procps
desktop-file-validate /usr/share/applications/omni-sql.desktop || fail "omni-sql.desktop"
id tester > /dev/null 2>&1 || useradd -m tester
chmod 777 "$out"
for kind in x11 wayland; do
  runuser -u tester -- env HOME=/home/tester bash "$(realpath "$0")" --window "$kind" "$out"
done
apt-get remove -y -q omni-sql > /dev/null
[[ ! -e $app && ! -e /usr/bin/omni-sql ]] || fail "removal leaves files"
ok "removed"
echo "Linux package test passed"
