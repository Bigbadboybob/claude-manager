#!/usr/bin/env bash
# Runtime dependencies only: called under the granted affinity and private env.
set -euo pipefail
stage=${1:?absolute labelled stage required}
[[ $stage = /* && -f $stage/OWNER.md && -f $stage/STAGED_SHA && $HOME = "$stage/home" && $TMPDIR = "$stage/tmp" && $XDG_CACHE_HOME = "$stage/cache" && $XDG_RUNTIME_DIR = "$stage/run" && $XDG_CONFIG_HOME = "$stage/config" && $XDG_DATA_HOME = "$stage/data" ]] || { echo 'All HOME/temp/XDG paths must be private to the stage' >&2; exit 1; }
for program in python3 uv jq curl tar xz sha256sum sha512sum timeout git taskset; do
  command -v "$program" >/dev/null || { echo "Missing staging prerequisite: $program" >&2; exit 1; }
done
[[ $(uname -sm) = 'Linux x86_64' ]] || { echo 'Pinned bundles require Linux x86_64' >&2; exit 1; }
cd "$stage"
sha256sum -c payload.sha256 --ignore-missing
[[ -x bin/cm-daemon ]] || { echo 'Missing prebuilt cm-daemon' >&2; exit 1; }
cd repo
node_sha=$(jq -er .sha256 scripts/antigravity/node-manifest.json)
printf '%s  %s\n' "$node_sha" "$stage/node.tar.xz" | sha256sum -c -
mkdir "$stage/node"
tar -xJf "$stage/node.tar.xz" --strip-components=1 -C "$stage/node"
rm -- "$stage/node.tar.xz"
scripts/antigravity/install-pinned.sh "$stage/bin/1.5.21"
export UV_CACHE_DIR="$stage/cache/uv" UV_PYTHON_INSTALL_DIR="$stage/data/uv/python" UV_NO_MANAGED_PYTHON=1
uv venv --python "$(command -v python3)" --no-python-downloads .venv
uv pip install --python .venv/bin/python --only-binary :all: -r mcp_server/requirements.txt
"$stage/node/bin/node" --version
printf 'STAGING_READY=%s\n' "$(cat "$stage/STAGED_SHA")"
