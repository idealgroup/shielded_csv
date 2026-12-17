# Screen recording of scripts/demo.sh, run for real against a local node.
# Re-record with:
#
#   ./scripts/record-demo.sh
#
# which runs this tape and then trims the launch and the closed session off
# either end. Running vhs on this tape directly leaves the untrimmed capture
# in docs/demo-raw.gif rather than the published docs/demo.gif, but needs the
# memory for it: vhs renders a gif from every frame held uncompressed, about
# 13 GB here. (vhs: https://github.com/charmbracelet/vhs)
#
# DEMO_PACE=1 makes the script type its commands out and hold on each result
# long enough to read; the run takes about 95 seconds, and the final Sleep
# outlasts it by a few, because record-demo.sh finds the end of the demo by
# the closed session that follows it.
#
# In DejaVu Sans Mono, which vhs renders with where its default, JetBrains
# Mono, is not installed, and without the pixel vhs adds between letters, the
# size comes to 221 columns by 50 rows. 221 is as long as a publication line
# in the node's log can get, and leaves each wallet pane 110: room for every
# line but the two that no pane this legible could hold, the payment request
# and the pair of hashes `pay` ends on. The node's publisher warning is the
# one other line that wraps. All three panes hold their whole transcript
# without scrolling.

Output docs/demo-raw.gif

Set Shell bash
Set FontSize 12
Set LetterSpacing 0
Set Width 1604
Set Height 748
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
Sleep 100s
