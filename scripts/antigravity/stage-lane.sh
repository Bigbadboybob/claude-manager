#!/usr/bin/env bash
# Run from cm-sessions only after a lane grant. No local builds or Python.
set -euo pipefail
host=${1:?usage: stage-lane.sh FULL_SSH_ALIAS EXACT_SHA ABSOLUTE_STAGE_DIR CPUS}
requested_sha=${2:?exact commit required}
stage=${3:?absolute lane directory required}
cpus=${4:?granted CPU list required}
[[ $host != -* && $host =~ ^[a-zA-Z0-9._-]+$ && $requested_sha =~ ^[a-f0-9]{40}$ && $stage =~ ^/home/[a-zA-Z0-9._/-]+/ag-slice1-lane$ && $stage != *'/../'* && $cpus =~ ^[0-9]+,[0-9]+$ ]] || { echo 'Invalid host, full SHA, stage path or two-CPU grant' >&2; exit 1; }
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
sha=$(git -C "$repo" rev-parse --verify "${requested_sha}^{commit}")
[[ $requested_sha = "$sha" ]] || { echo 'Pass the complete exact commit SHA' >&2; exit 1; }
artifacts=$HOME/.local/share/antigravity-slice1
[[ -f $artifacts/OWNER.md ]] || { echo 'Create the labelled private artifact root first' >&2; exit 1; }
transfer=$(mktemp -d "$artifacts/node-transfer-XXXXXXXX")
cat > "$transfer/OWNER.md" <<'OWNER'
session: AG-Slice1 archive staging
created: 2026-12-01
purpose: checksum-verified Node tarball for transfer to an authorized lane
keep: nothing
delete-after: staging invocation exits
OWNER
trap 'rm -rf -- "$transfer"' EXIT
git -C "$repo" show "$sha:scripts/antigravity/node-manifest.json" > "$transfer/manifest.json"
curl --fail --silent --show-error --location "$(jq -er .url "$transfer/manifest.json")" -o "$transfer/node.tar.xz"
printf '%s  %s\n' "$(jq -er .sha256 "$transfer/manifest.json")" "$transfer/node.tar.xz" | sha256sum -c -
# Refuse to overwrite anyone's stage. There is no remote GitHub connection.
ssh "$host" "umask 077; mkdir '$stage' && mkdir '$stage/repo' && cat > '$stage/OWNER.md'" <<OWNER
session: AG-Slice1 / ts-18ed2f09573f58e4-c
created: $(date -u +%F)
purpose: exact $sha plain-lane runtime smoke, granted CPUs $cpus
keep: evidence/ until copied back to cm-sessions
delete-after: runtime result copied back; remove the entire stage
bulk: cargo cache, target, venv and tools may exceed 5 GB while staging; disposable
OWNER
git -C "$repo" archive --format=tar.gz "$sha" | ssh "$host" "tar -xzf - -C '$stage/repo'"
printf '%s\n' "$sha" | ssh "$host" "cat > '$stage/STAGED_SHA'"
ssh "$host" "cat > '$stage/node.tar.xz'" < "$transfer/node.tar.xz"
ssh "$host" "taskset -c '$cpus' bash '$stage/repo/scripts/antigravity/prepare-lane.sh' '$stage'"
printf 'STAGED_SHA=%s\nSTAGE=%s\n' "$sha" "$stage"
