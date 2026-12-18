#!/usr/bin/env bash
# Record docs/demo.gif from docs/demo.tape.
#
# vhs captures the whole session: the shell prompt the demo is launched from,
# and the empty terminal left behind once the tmux session closes. This script
# cuts both ends off and encodes the rest with a pause on the finished state,
# so the published gif opens inside the three-pane layout and ends on the
# balances.
#
# vhs is asked for its frames rather than for a gif: to render one it holds
# every frame in memory uncompressed, about 13 GB for this tape. The frames go
# to a scratch directory rather than docs/, so a failed or interrupted run
# cannot replace the committed recording with an untrimmed one.
#
# Needs vhs (https://github.com/charmbracelet/vhs) and ffmpeg; the flake's
# record shell has both: nix develop .#record -c ./scripts/record-demo.sh
set -euo pipefail

cd "$(dirname "$0")/.."

OUT=docs/demo.gif
TAPE=docs/demo.tape
HOLD=2.5        # seconds to hold the last frame before the loop restarts
COLORS=128

# The tape's own settings. The framerate is used for both reading the capture
# back and writing the result: ffmpeg would otherwise read the frames at its
# own default rate, and the difference plays back as fast motion.
tape_set() { awk -v key="$1" '$1 == "Set" && $2 == key { print $3 }' "$TAPE"; }
FPS=$(tape_set Framerate)
FPS=${FPS:-15}
WIDTH=$(tape_set Width)
HEIGHT=$(tape_set Height)

for tool in vhs ffmpeg; do
  command -v "$tool" >/dev/null || { echo "$tool is not installed" >&2; exit 1; }
done

# The demo binds the default service ports. Recording against someone else's
# node silently produces a wrong ledger, so refuse rather than film it.
for port in 8080 8090 8100 8120; do
  if (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
    echo "port $port is in use — stop what is listening before recording" >&2
    exit 1
  fi
done

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
mkdir "$WORK/frames"

# The tape's Output is a gif; a directory in its place gets two pngs per
# frame, the text and the cursor. -o cannot ask for that, so the tape goes in
# on stdin with the line swapped.
echo "recording $TAPE (this takes a couple of minutes)…"
sed "s|^Output .*|Output \"$WORK/layers/\"|" "$TAPE" | vhs

# Lay the cursor over the text and centre the terminal in the tape's size, on
# the theme's background, which the corner of the text layer gives.
echo "trimming…"
bg=$(ffmpeg -v error -i "$WORK/layers/frame-text-00001.png" -vf crop=1:1:0:0 \
  -f rawvideo -pix_fmt rgb24 - | od -An -tx1 | tr -d ' \n')
ffmpeg -v error -framerate "$FPS" -i "$WORK/layers/frame-text-%05d.png" \
  -framerate "$FPS" -i "$WORK/layers/frame-cursor-%05d.png" \
  -filter_complex "[0][1]overlay=format=rgb,pad=$WIDTH:$HEIGHT:(ow-iw)/2:(oh-ih)/2:0x$bg" \
  "$WORK/frames/%05d.png"

# Two different signals, because the two ends do not look alike. The launch is
# a bare shell prompt, which typing the launch command grows by a quarter; tmux
# opening jumps the frame size sharply, by two thirds even with the panes still
# empty. The tail is the closed session — a nearly blank screen, so every frame
# of the demo proper encodes far larger than the final one. Both are ratios
# rather than fixed sizes, and neither is confused by the cursor blinking
# through the closing frames.
read -r first last < <(
  cd "$WORK/frames"
  stat -c '%n %s' *.png | sort | awk '
    { size[NR] = $2 }
    END {
      for (i = 1; i <= NR; i++)
        if (size[i] >= size[1] * 1.5) { first = i; break }
      for (i = 1; i <= NR; i++)
        if (size[i] >= size[NR] * 2) last = i
      print first, last
    }'
)

if [ -z "${first:-}" ] || [ -z "${last:-}" ] || [ "$first" -ge "$last" ]; then
  echo "could not find the demo in the recording — is the tape still valid?" >&2
  exit 1
fi
total=$(ls "$WORK/frames" | wc -l)
echo "  kept frames $first–$last of $total"

# Two passes: one palette for the whole clip, so colours do not shift mid-run.
count=$((last - first))
filter="select='lte(n\,$count)',setpts=N/$FPS/TB"
ffmpeg -v error -start_number "$first" -framerate "$FPS" -i "$WORK/frames/%05d.png" \
  -vf "$filter,palettegen=stats_mode=diff:max_colors=$COLORS" "$WORK/palette.png"
ffmpeg -v error -start_number "$first" -framerate "$FPS" -i "$WORK/frames/%05d.png" \
  -i "$WORK/palette.png" \
  -filter_complex "[0]$filter,tpad=stop_mode=clone:stop_duration=$HOLD[v];[v][1]paletteuse=dither=bayer:bayer_scale=4:diff_mode=rectangle" \
  -loop 0 "$WORK/demo.gif"

# Lossless squeeze, if it is around: it packs the same frames about a fifth
# smaller than ffmpeg does.
if command -v gifsicle >/dev/null; then
  gifsicle -O3 "$WORK/demo.gif" -o "$WORK/opt.gif" && mv "$WORK/opt.gif" "$WORK/demo.gif"
fi

mv "$WORK/demo.gif" "$OUT"
LC_ALL=C printf 'wrote %s (%s, %.1fs)\n' "$OUT" \
  "$(du -h "$OUT" | cut -f1)" \
  "$(ffprobe -v error -show_entries format=duration -of default=nw=1:nk=1 "$OUT")"
