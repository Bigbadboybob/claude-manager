#!/usr/bin/env bash
# Transfer prebuilt files only. No local/remote Rust compilation or Python here.
set -euo pipefail
host=${1:?usage: stage-lane.sh FULL_SSH_ALIAS EXACT_SHA ABSOLUTE_STAGE_DIR CPUS}
requested_sha=${2:?exact commit required}
stage=${3:?absolute lane directory required}
cpus=${4:?granted CPU list required}
[[ $host != -* && $host =~ ^[a-zA-Z0-9._-]+$ && $requested_sha =~ ^[a-f0-9]{40}$ && $stage =~ ^/home/[a-zA-Z0-9._/-]+/ag-slice1-lane$ && $stage != *'/../'* && $cpus =~ ^[0-9]+,[0-9]+$ ]] || { echo 'Invalid host, full SHA, stage path or two-CPU grant' >&2; exit 1; }
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
sha=$(git -C "$repo" rev-parse --verify "${requested_sha}^{commit}")
[[ $requested_sha = "$sha" ]] || exit 1
artifacts=$HOME/.local/share/antigravity-slice1
bundle=$artifacts/bundles/$sha.tar.gz
[[ -f $artifacts/OWNER.md && -f $bundle && -f $bundle.sha256 ]] || { echo 'Run build-bundle.sh for this SHA on cm-sessions first' >&2; exit 1; }
(cd "$artifacts/bundles" && sha256sum -c "$sha.tar.gz.sha256")
bundle_sha=$(sha256sum "$bundle" | awk '{print $1}')
transfer=$(mktemp -d "$artifacts/node-transfer-XXXXXXXX")
cat > "$transfer/OWNER.md" <<'OWNER'
session: AG-Slice1 archive staging
created: 2026-12-01
purpose: checksum-verified Node tarball for transfer to an authorized lane
keep: nothing
delete-after: staging invocation exits
OWNER
trap 'rm -r -- "$transfer"' EXIT
git -C "$repo" show "$sha:scripts/antigravity/node-manifest.json" > "$transfer/manifest.json"
curl --fail --silent --show-error --location "$(jq -er .url "$transfer/manifest.json")" -o "$transfer/node.tar.xz"
printf '%s  %s\n' "$(jq -er .sha256 "$transfer/manifest.json")" "$transfer/node.tar.xz" | sha256sum -c -
# Every remote command, including bootstrap and file transfer, gets private
# HOME/temp/XDG paths. No login config, Cargo/rustup, global uv cache or /tmp.
remote() {
  local quoted
  printf -v quoted '%q' "$1"
  ssh "$host" "env -i PATH='/home/lucas/.local/bin:/usr/local/bin:/usr/bin:/bin' HOME='$stage/home' TMPDIR='$stage/tmp' XDG_RUNTIME_DIR='$stage/run' XDG_CACHE_HOME='$stage/cache' XDG_CONFIG_HOME='$stage/config' XDG_DATA_HOME='$stage/data' PYTHONPYCACHEPREFIX='$stage/cache/pycache' CM_AGY_STAGE='$stage' bash -c $quoted"
}
remote 'set -eu; umask 077; mkdir "$CM_AGY_STAGE"; mkdir "$CM_AGY_STAGE/home" "$CM_AGY_STAGE/tmp" "$CM_AGY_STAGE/run" "$CM_AGY_STAGE/cache" "$CM_AGY_STAGE/config" "$CM_AGY_STAGE/data"; cat > "$CM_AGY_STAGE/OWNER.md"' <<OWNER
session: AG-Slice1 / ts-18ed2f09573f58e4-c
created: $(date -u +%F)
purpose: exact $sha plain-lane runtime smoke, granted CPUs $cpus
keep: evidence/runtime-smoke.log until copied back to cm-sessions
delete-after: runtime result copied back; remove the entire stage
OWNER
remote 'cat > "$CM_AGY_STAGE/bundle.tar.gz"' < "$bundle"
remote "set -eu; cd '$stage'; printf '%s  %s\n' '$bundle_sha' bundle.tar.gz | sha256sum -c -; tar -xzf bundle.tar.gz; sha256sum -c payload.sha256; test \"\$(cat STAGED_SHA)\" = '$sha'; mkdir repo; tar -xzf source.tar.gz -C repo; rm -- bundle.tar.gz source.tar.gz"
remote 'cat > "$CM_AGY_STAGE/node.tar.xz"' < "$transfer/node.tar.xz"
remote "set -eu; cd '$stage'; taskset -c '$cpus' bash repo/scripts/antigravity/prepare-lane.sh '$stage'"
printf 'STAGED_SHA=%s\nSTAGE=%s\n' "$sha" "$stage"
