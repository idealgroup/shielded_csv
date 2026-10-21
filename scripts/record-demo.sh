#!/usr/bin/env bash
# Record docs/demo.gif from docs/demo.tape.
#
# vhs captures the whole session: the shell prompt the demo is launched from,
# and the empty terminal left behind once the tmux session closes. This script
# cuts both ends off and re-encodes with a pause on the finished state, so the
# published gif opens inside the three-pane layout and ends on the balances.
#
# vhs writes to a scratch file rather than docs/demo.gif, so a failed or
# interrupted run cannot replace the committed recording with an untrimmed one.
#
# Needs vhs (https://github.com/charmbracelet/vhs) and ffmpeg.
set -euo pipefail

cd "$(dirname "$0")/.."

OUT=docs/demo.gif
TAPE=docs/demo.tape
HOLD=2.5        # seconds to hold the last frame before the loop restarts
COLORS=128

# The tape's own framerate, used for both reading the capture back and writing
# the result: ffmpeg would otherwise re-read the gif at its own default rate,
# and the difference plays back as slow motion.
FPS=$(awk '$1 == "Set" && $2 == "Framerate" { print $3 }' "$TAPE")
FPS=${FPS:-15}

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

echo "recording $TAPE (this takes a couple of minutes)…"
vhs -o "$WORK/raw.gif" "$TAPE"

echo "trimming…"
ffmpeg -v error -i "$WORK/raw.gif" -r "$FPS" "$WORK/frames/%05d.png"

# Two different signals, because the two ends do not look alike. The launch is
# a bare shell prompt; tmux opening jumps the frame size sharply, even with the
# panes still empty. The tail is the closed session — a nearly blank screen, so
# every frame of the demo proper encodes far larger than the final one. Both
# are ratios rather than fixed sizes, and neither is confused by the cursor
# blinking through the closing frames.
read -r first last < <(
  cd "$WORK/frames"
  stat -c '%n %s' *.png | sort | awk '
    { size[NR] = $2 }
    END {
      for (i = 1; i <= NR; i++)
        if (size[i] >= size[1] * 1.3) { first = i; break }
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

# Lossless squeeze, if it is around: re-encoding vhs's already-quantised gif
# costs some redundancy back, and this recovers part of it.
if command -v gifsicle >/dev/null; then
  gifsicle -O3 "$WORK/demo.gif" -o "$WORK/opt.gif" && mv "$WORK/opt.gif" "$WORK/demo.gif"
fi

mv "$WORK/demo.gif" "$OUT"
LC_ALL=C printf 'wrote %s (%s, %.1fs)\n' "$OUT" \
  "$(du -h "$OUT" | cut -f1)" \
  "$(ffprobe -v error -show_entries format=duration -of default=nw=1:nk=1 "$OUT")"
