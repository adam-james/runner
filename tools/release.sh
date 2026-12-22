#!/usr/bin/env bash
# Builds a tool for release from its tag, e.g. `tools/release.sh weather-v0.1.0`:
# dist/weather.wasm, with tools/weather/manifest.toml inside, and dist/notes.md.
# Publishes nothing; .github/workflows/release-tool.yml does, when a tag is pushed.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

fail() { echo "release.sh: $*" >&2; exit 1; }

tag=${1:-}
[[ $tag =~ ^([a-z][a-z0-9-]*)-v([0-9]+\.[0-9]+\.[0-9]+)$ ]] ||
    fail "'$tag' isn't a tool's tag, like weather-v0.1.0"
tool=${BASH_REMATCH[1]} version=${BASH_REMATCH[2]}

manifest=tools/$tool/manifest.toml
[[ -f $manifest ]] || fail "no $manifest, so $tool can't be released"
actual=$(sed -nE 's/^version = "(.*)"$/\1/p' "tools/$tool/Cargo.toml" | head -n 1)
[[ $actual == "$version" ]] ||
    fail "$tag doesn't match version $actual in tools/$tool/Cargo.toml"

target=${CARGO_TARGET_DIR:-target}
cargo build --locked --release --target wasm32-wasip2 -p "$tool"
mkdir -p dist
packed=$(cargo run --locked --quiet -p runner -- tools pack \
    "$target/wasm32-wasip2/release/${tool//-/_}.wasm" "$manifest" --out "dist/$tool.wasm")
digest=${packed%% *}
digest=${digest#sha256:}
[[ $digest =~ ^[0-9a-f]{64}$ ]] || fail "no digest from tools pack: $packed"

repo=${GITHUB_REPOSITORY:-adam-james/runner}
cat > dist/notes.md <<NOTES
\`\`\`bash
runner tools add $tool \\
  https://github.com/$repo/releases/download/$tag/$tool.wasm \\
  --sha256 $digest
\`\`\`

It asks for:

\`\`\`toml
$(grep -v '^#' "$manifest")
\`\`\`

Built from $(git rev-parse HEAD). To check that before installing:

\`\`\`bash
gh release download $tag --repo $repo --pattern $tool.wasm
gh attestation verify $tool.wasm --repo $repo \\
  --signer-workflow $repo/.github/workflows/release-tool.yml \\
  --source-ref refs/tags/$tag
\`\`\`
NOTES
echo "$digest  dist/$tool.wasm"
