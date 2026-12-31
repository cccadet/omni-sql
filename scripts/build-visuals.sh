#!/usr/bin/env bash
# Builds the local-analysis GIF and the social card from the captures in
# docs/images/app, and copies what the landing page shows to website/assets/app.
# Runs on Windows (Git Bash); needs ffmpeg and Chrome (CHROME sets its path).
set -euo pipefail
cd "$(dirname "$0")/.."
app=docs/images/app
work=$(mktemp -d)
font='C\:/Windows/Fonts/segoeui.ttf'

captions=(
  "1 of 6   Run a query on your database"
  "2 of 6   Choose Analyze locally"
  "3 of 6   Copy the full result into DuckDB"
  "4 of 6   Import a CSV and check the preview"
  "5 of 6   Join both, with completion"
  "6 of 6   One answer from both sources: South missed its target"
)
seconds=(2.5 1.8 2.2 2.5 2.5 4.5)

: > "$work/list.txt"
for i in 1 2 3 4 5 6; do
  ffmpeg -v error -y -i "$app/local-analysis/$i.png" -vf \
    "pad=1360:910:0:0:color=0x151719,drawtext=fontfile='$font':text='${captions[$((i - 1))]/: /\\: }':fontsize=26:fontcolor=0xffbd2e:x=28:y=864,scale=1100:-2:flags=lanczos" \
    "$work/$i.png"
  printf "file '%s.png'\nduration %s\n" "$i" "${seconds[$((i - 1))]}" >> "$work/list.txt"
done
echo "file '6.png'" >> "$work/list.txt"
ffmpeg -v error -y -f concat -i "$work/list.txt" -filter_complex \
  "split[a][b];[a]palettegen=max_colors=128[p];[b][p]paletteuse=dither=none:diff_mode=rectangle" \
  -fps_mode vfr -loop 0 "$app/local-analysis.gif"

chrome="${CHROME:-/c/Program Files/Google/Chrome/Application/chrome.exe}"
root=$(pwd -W)
"$chrome" --headless --disable-gpu --hide-scrollbars --allow-file-access-from-files \
  --user-data-dir="$(cygpath -m "$work")/chrome" --window-size=1280,640 \
  --screenshot="$root/$app/social-card.png" "file:///$root/scripts/visuals/social-card.html" 2>/dev/null

mkdir -p website/assets/app
for name in workspace-dark cte-completion dialect-quick-fix row-editing connection-switcher mcp-approval social-card; do
  cp "$app/$name.png" "website/assets/app/$name.png"
done
cp "$app/local-analysis/6.png" website/assets/app/local-join.png
cp "$app/local-analysis.gif" website/assets/app/local-analysis.gif
ls -l "$app/local-analysis.gif" "$app/social-card.png"
echo "Temporary frames: $work"
