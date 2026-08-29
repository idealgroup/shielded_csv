# Screen recording for docs/demo.gif — the script in scripts/demo.sh, run for
# real against a local node. Re-record with:
#
#   vhs docs/demo.tape
#
# (vhs: https://github.com/charmbracelet/vhs)
#
# DEMO_PACE=1 makes the script type its commands out and hold on each result
# long enough to read; the run takes about 40 seconds, and the final Sleep is
# sized to end on the finished state rather than on the closed session. The
# size is chosen so that each wallet pane is wide enough for a 64-hex address
# line and tall enough for the sender's coin proof, which wraps to about a
# dozen rows.

Output docs/demo.gif

Set Shell bash
Set FontSize 12
Set Width 1520
Set Height 944
Set Padding 16
Set Framerate 15
Set TypingSpeed 45ms
Set Theme "Catppuccin Mocha"

# Build off-camera. The launch itself is recorded and trimmed afterwards, so
# the published gif opens inside the tmux session rather than on a prompt.
Hide
Type "cargo build --release --quiet --bins" Enter
Wait
Type "export DEMO_PACE=1" Enter
Type "clear" Enter
Show

Sleep 1s
Type "./scripts/demo.sh" Enter
Sleep 72s
