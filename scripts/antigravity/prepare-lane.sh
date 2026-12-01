#!/usr/bin/env bash
# Invoked by stage-lane.sh under the granted CPU affinity; network allowed only here.
set -euo pipefail
stage=${1:?absolute labelled stage required}
[[ $stage = /* && -f $stage/OWNER.md && -f $stage/STAGED_SHA ]] || exit 1
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"
for program in cargo rustc cc pkg-config python3 uv jq curl tar xz sha256sum sha512sum timeout git taskset; do
  command -v "$program" >/dev/null || { echo "Missing staging prerequisite: $program" >&2; exit 1; }
done
[[ $(uname -sm) = 'Linux x86_64' ]] || { echo 'Pinned bundles require Linux x86_64' >&2; exit 1; }
cd "$stage/repo"
node_sha=$(jq -er .sha256 scripts/antigravity/node-manifest.json)
printf '%s  %s\n' "$node_sha" "$stage/node.tar.xz" | sha256sum -c -
mkdir "$stage/node"
tar -xJf "$stage/node.tar.xz" --strip-components=1 -C "$stage/node"
rm -- "$stage/node.tar.xz"
scripts/antigravity/install-pinned.sh "$stage/bin/1.5.21"
export CARGO_HOME="$stage/cargo" CARGO_TARGET_DIR="$stage/target" CARGO_BUILD_JOBS=2 UV_CACHE_DIR="$stage/uv-cache"
uv venv --python python3 --python-preference only-system .venv
uv pip install --python .venv/bin/python -r mcp_server/requirements.txt
cargo fetch --locked
cargo build --workspace --locked --offline --jobs 2
"$stage/node/bin/node" --version
printf 'STAGING_READY=%s\n' "$(cat "$stage/STAGED_SHA")"
