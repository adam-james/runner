#!/usr/bin/env bash
# Builds a tool for release from its tag, e.g. `tools/release.sh weather-v0.1.1`:
# dist/weather.wasm, with tools/weather/manifest.toml inside, and dist/notes.md,
# how to install it. Or a provider, e.g. `tools/release.sh provider-openai-v0.1.0`:
# dist/provider-openai.wasm, as it was built, and how to check it.
# Publishes nothing; .github/workflows/release-tool.yml does, when a tag is pushed.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

fail() { echo "release.sh: $*" >&2; exit 1; }

tag=${1:-}
[[ $tag =~ ^([a-z][a-z0-9-]*)-v([0-9]+\.[0-9]+\.[0-9]+)$ ]] ||
    fail "'$tag' isn't a tag to release, like weather-v0.1.1 or provider-openai-v0.1.0"
tool=${BASH_REMATCH[1]} version=${BASH_REMATCH[2]}

manifest=tools/$tool/manifest.toml
crate=$tool dir=tools/$tool
if [[ $tool == provider-* ]]; then
    crate=${tool#provider-} dir=providers/${tool#provider-}
    # It would be published under the same name.
    [[ ! -e tools/$tool ]] || fail "tools/$tool has a provider's name"
    [[ -f $dir/Cargo.toml ]] || fail "no $dir, so $tool can't be released"
else
    [[ -f $manifest ]] || fail "no $manifest, so $tool can't be released"
fi
actual=$(sed -nE 's/^version = "(.*)"$/\1/p' "$dir/Cargo.toml" | head -n 1)
[[ $actual == "$version" ]] ||
    fail "$tag doesn't match version $actual in $dir/Cargo.toml"

target=${CARGO_TARGET_DIR:-target}
built=$target/wasm32-wasip2/release/${crate//-/_}.wasm
repo=${GITHUB_REPOSITORY:-adam-james/zaun}
cargo build --locked --release --target wasm32-wasip2 -p "$crate"
mkdir -p dist

if [[ $tool == provider-* ]]; then
    # Without a manifest: what a provider may reach is up to zaun, not to it.
    cp "$built" "dist/$tool.wasm"
    # macOS may have only shasum.
    sum=$(sha256sum "dist/$tool.wasm" 2>/dev/null || shasum -a 256 "dist/$tool.wasm")
    digest=${sum%% *}
    [[ $digest =~ ^[0-9a-f]{64}$ ]] || fail "no digest for dist/$tool.wasm"
    cat > dist/notes.md <<NOTES
Published \`ghcr.io/$repo/$tool:$version\`

SHA-256: \`$digest\`

Built from $(git rev-parse HEAD). To check that:

\`\`\`bash
gh attestation verify oci://ghcr.io/$repo/$tool:$version --repo $repo \\
  --signer-workflow $repo/.github/workflows/release-tool.yml \\
  --source-ref refs/tags/$tag
\`\`\`
NOTES
    echo "$digest  dist/$tool.wasm"
    exit
fi

packed=$(cargo run --locked --quiet -p zaun -- tools pack \
    "$built" "$manifest" --out "dist/$tool.wasm")
digest=${packed%% *}
digest=${digest#sha256:}
[[ $digest =~ ^[0-9a-f]{64}$ ]] || fail "no digest from tools pack: $packed"

cat > dist/notes.md <<NOTES
\`\`\`bash
zaun tools add $tool \\
  ghcr.io/$repo/$tool:$version \\
  --sha256 $digest
\`\`\`

It asks for:

\`\`\`toml
$(grep -v '^#' "$manifest")
\`\`\`

Built from $(git rev-parse HEAD). To check that before installing:

\`\`\`bash
gh attestation verify oci://ghcr.io/$repo/$tool:$version --repo $repo \\
  --signer-workflow $repo/.github/workflows/release-tool.yml \\
  --source-ref refs/tags/$tag
\`\`\`
NOTES
echo "$digest  dist/$tool.wasm"
