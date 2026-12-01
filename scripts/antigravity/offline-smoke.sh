#!/usr/bin/env bash
# Python runtime lane ONLY. Never run this on cm-sessions.
set -euo pipefail
[[ ${CM_AGY_RUNTIME_LANE:-0} = 1 ]] || { echo 'Set CM_AGY_RUNTIME_LANE=1 only on an authorized Python runtime lane.' >&2; exit 1; }
: "${CM_AGY_BINARY:?Set CM_AGY_BINARY to the pinned, checksum-verified 1.5.21 agy binary}"
[[ -x $CM_AGY_BINARY && $CM_AGY_BINARY = /* ]] || { echo 'CM_AGY_BINARY must be an executable absolute path' >&2; exit 1; }
[[ -x .venv/bin/python ]] || { echo 'Prepare the repository .venv with mcp_server/requirements.txt on the lane first.' >&2; exit 1; }
slice_root=$HOME/.local/share/antigravity-slice1
mkdir -p "$slice_root/evidence"
if [[ ! -f $slice_root/OWNER.md ]]; then
  cat > "$slice_root/OWNER.md" <<'OWNER'
session: AG-Slice1 runtime acceptance lane
created: 2026-12-01
purpose: isolated agy fake-model/CM runtime smoke
keep: evidence/, bin/ (pinned CLI)
delete-after: review PASS; lane-target/ removed automatically
OWNER
fi
export CARGO_TARGET_DIR="$slice_root/lane-target"
export CARGO_BUILD_JOBS=2
[[ ! -e $CARGO_TARGET_DIR ]] || { echo 'lane-target already exists; leave it for its owner to inspect.' >&2; exit 1; }
mkdir -p "$CARGO_TARGET_DIR"
cat > "$CARGO_TARGET_DIR/OWNER.md" <<'OWNER'
session: AG-Slice1 runtime target
created: 2026-12-01
purpose: disposable Cargo build for the isolated runtime smoke
keep: nothing; evidence is copied to the parent before deletion
delete-after: this invocation exits
OWNER
cleanup() {
  if [[ -d $CARGO_TARGET_DIR/antigravity-smoke-evidence ]]; then
    cp -a "$CARGO_TARGET_DIR/antigravity-smoke-evidence/." "$slice_root/evidence/"
  fi
  node - "$CARGO_TARGET_DIR" <<'JS'
const fs = require('node:fs'), path = require('node:path');
const target = process.argv[2];
if (path.basename(target) !== 'lane-target' || !fs.readFileSync(path.join(target,'OWNER.md'),'utf8').includes('session: AG-Slice1 runtime target')) {
  throw Error('refusing to delete a target without this invocation\'s ownership label');
}
fs.rmSync(target, {recursive:true});
JS
}
# All sockets, config, logs, onboarding fixtures and conversations live in a
# throwaway HOME. cm-test-isolated unshares networking; only loopback remains.
trap cleanup EXIT
scripts/cm-test-isolated bash -c 'set -euo pipefail; cargo build --workspace --offline --jobs 2; timeout 240s node scripts/antigravity/offline-smoke.cjs' 2>&1 | tee "$slice_root/evidence/runtime-smoke.log"
