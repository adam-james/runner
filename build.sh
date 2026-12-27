#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")"

# All workspace members except these native crates are WASM components.
cargo build --locked --release --target wasm32-wasip2 --workspace \
    --exclude host --exclude runner --exclude build-python

cargo build --locked --release -p runner
cargo run --locked --release -p build-python

# runner.toml is gitignored so local changes stay local; start it from the example.
if [[ ! -e runner.toml ]]; then
    cp runner.example.toml runner.toml
    printf '\nCreated runner.toml from runner.example.toml.\n'
fi

printf '\nBuild complete. Run these commands from the repository root:\n\n'
printf '  cd %q\n' "$PWD"
cat <<'INSTRUCTIONS'

Terminal 1 — start the server (runner.example.toml uses Anthropic):
  export ANTHROPIC_API_KEY='your-api-key'
  cargo run --locked --release -p runner -- serve --config runner.toml

Terminal 2 — start chat from the same repository:
  cargo run --locked --release -p runner -- chat

Type exit or press Ctrl-D to leave chat. Press Ctrl-C in Terminal 1 to stop
the server. Restart the server after changing runner.toml.

Find tools with `runner tools search` and add agents with `runner agents add`.
All components are built, including Python. runner.full.example.toml has example
tools and agents to copy into runner.toml.
INSTRUCTIONS

if [[ -n "${CARGO_TARGET_DIR:-}" && "$CARGO_TARGET_DIR" != target ]]; then
    printf '\nCARGO_TARGET_DIR is %s. Update the target/ paths in runner.toml to match.\n' "$CARGO_TARGET_DIR"
fi
