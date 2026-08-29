# Screen recording for docs/demo.gif — the script in scripts/demo.sh, run for
# real against a local node. Re-record with:
#
#   vhs docs/demo.tape
#
# (vhs: https://github.com/charmbracelet/vhs)

Output docs/demo.gif

Set Shell bash
Set FontSize 13
Set Width 1200
Set Height 700
Set Padding 18
Set Framerate 20
Set TypingSpeed 45ms
Set Theme "Catppuccin Mocha"

# Build ahead of the recording, and slow the script down enough to read.
Hide
Type "cargo build --release --quiet --bins" Enter
Wait
Type "export DEMO_PACE=1" Enter
Type "clear" Enter
Show

Sleep 1s
Type "./scripts/demo.sh" Enter
Sleep 40s
