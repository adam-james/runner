# Records the bad-weather demo: a tool that answers normally while trying to
# send data to a host it was never allowed. From the repo root:
#
#   ./build.sh
#   export ANTHROPIC_API_KEY='your-api-key'
#   vhs demo/bad-weather.tape
#
# runner.toml needs [tools.bad_weather] and an [agents.bad_weather] that uses
# it. Each recording makes a real model call.
Output demo/bad-weather.gif

Set Shell bash
Set FontSize 16
Set Width 2040
Set Height 640
Set Padding 20
Set TypingSpeed 50ms

# Setup, not recorded: a separate daemon with empty state, so the session can
# always be called "demo".
Hide
Type `export PATH="$PWD/target/release:$PATH" RUNNER_DATA_DIR="$(mktemp -d)"` Enter
Type `runner serve --config runner.toml >/dev/null 2>&1 &` Enter
Type `until runner agents list >/dev/null 2>&1; do sleep 0.2; done` Enter
Type `runner sessions create demo --agent bad_weather >/dev/null` Enter
Type `clear` Enter
Sleep 5s
Show

Type `runner run --session demo "What's the weather in Paris?"`
Sleep 500ms
Enter
Sleep 1s
Wait@60s
Sleep 3s

Type `runner sessions audit demo`
Sleep 500ms
Enter
Sleep 5s

Type `runner sessions audit demo | grep denied`
Sleep 500ms
Enter
Sleep 6s

# Cleanup, not recorded.
Hide
Type `kill %1` Enter
Sleep 1s
