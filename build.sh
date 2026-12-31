#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")"

# All workspace members except these native crates are WASM components.
cargo build --locked --release --target wasm32-wasip2 --workspace \
    --exclude host --exclude zaun --exclude build-python

cargo build --locked --release -p zaun
cargo run --locked --release -p build-python

# zaun.toml is gitignored so local changes stay local; start it from the example.
if [[ ! -e zaun.toml ]]; then
    cp zaun.example.toml zaun.toml
    printf '\nCreated zaun.toml from zaun.example.toml.\n'
fi

printf '\nBuild complete. Run these commands from the repository root:\n\n'
printf '  cd %q\n' "$PWD"
cat <<'INSTRUCTIONS'

Terminal 1 — choose a provider (Anthropic, OpenAI or Ollama), then start the
server. Set its API key first; Ollama needs none:
  export ANTHROPIC_API_KEY='your-api-key'
  cargo run --locked --release -p zaun -- init
  cargo run --locked --release -p zaun -- serve --config zaun.toml

Terminal 2 — start chat from the same repository:
  cargo run --locked --release -p zaun -- chat

Type exit or press Ctrl-D to leave chat. Press Ctrl-C in Terminal 1 to stop
the server. Restart the server after changing zaun.toml.

Find tools with `zaun tools search` and add agents with `zaun agents add`.
All components are built, including Python. zaun.full.example.toml has example
tools and agents to copy into zaun.toml.
INSTRUCTIONS

if [[ -n "${CARGO_TARGET_DIR:-}" && "$CARGO_TARGET_DIR" != target ]]; then
    printf '\nCARGO_TARGET_DIR is %s. Update the target/ paths in zaun.toml to match.\n' "$CARGO_TARGET_DIR"
fi
