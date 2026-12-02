#!/usr/bin/env bash
# Python runtime lane ONLY. Never run this on cm-sessions.
set -euo pipefail
[[ ${CM_AGY_RUNTIME_LANE:-0} = 1 ]] || { echo 'Set CM_AGY_RUNTIME_LANE=1 only on an authorized Python runtime lane.' >&2; exit 1; }
: "${CM_AGY_STAGE:?Set CM_AGY_STAGE to the prepared absolute lane directory}"
: "${CM_AGY_EXPECT_SHA:?Set CM_AGY_EXPECT_SHA to the full reviewed SHA}"
stage=$(cd -- "$CM_AGY_STAGE" && pwd)
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
[[ $repo = "$stage/repo" && -f $stage/OWNER.md && $(cat "$stage/STAGED_SHA") = "$CM_AGY_EXPECT_SHA" ]] || { echo 'Stage does not match the reviewed archive SHA' >&2; exit 1; }
[[ $HOME = "$stage/home" && $TMPDIR = "$stage/tmp" && $XDG_RUNTIME_DIR = "$stage/run" && $XDG_CACHE_HOME = "$stage/cache" && $XDG_CONFIG_HOME = "$stage/config" && $XDG_DATA_HOME = "$stage/data" ]] || { echo 'Invoke with the private HOME/temp/XDG environment from the lane sheet' >&2; exit 1; }
[[ -x $stage/node/bin/node && -x $stage/bin/1.5.21/agy && -x $stage/bin/cm-daemon && -x $repo/.venv/bin/python ]] || { echo 'Run prepare-lane.sh before the offline command' >&2; exit 1; }
(cd "$stage" && sha256sum -c payload.sha256 --ignore-missing)
cd "$repo"
mkdir "$stage/runtime" "$stage/evidence"
chmod 700 "$stage/runtime"
cleanup() {
  local attempt
  for attempt in 1 2 3 4 5; do
    if rm -r -- "$stage/runtime" 2>/dev/null || [[ ! -e $stage/runtime ]]; then return 0; fi
    sleep 0.2
  done
  printf 'cleanup diagnostic: runtime directory remains: %s\n' "$stage/runtime" >> "$stage/evidence/runtime-smoke.log"
}
trap cleanup EXIT
allowed=$(awk -F: '/Cpus_allowed_list/ { gsub(/[ \t]/,"",$2); split($2,a,","); n=0; for(i in a){ split(a[i],b,"-"); n += (b[2] == "" ? 1 : b[2]-b[1]+1); } if(n<1 || n>2)exit 1; print $2; }' /proc/self/status) || { echo 'Run under taskset with at most two granted CPUs' >&2; exit 1; }
printf 'STAGED_SHA=%s\nCPUS=%s\nSTART_UTC=%s\n' "$CM_AGY_EXPECT_SHA" "$allowed" "$(date -u +%FT%TZ)" | tee "$stage/evidence/runtime-smoke.log"
set +e
# Empty environment: no inherited CM/API/DB/auth settings. These commands do
# no dependency installation or Cargo build. Only local fake-model HTTP is used.
env -i HOME="$stage/runtime/home" XDG_RUNTIME_DIR="$stage/runtime" TMPDIR="$stage/runtime" \
  XDG_CACHE_HOME="$stage/runtime/cache" XDG_CONFIG_HOME="$stage/runtime/config" XDG_DATA_HOME="$stage/runtime/data" \
  PYTHONPYCACHEPREFIX="$stage/runtime/cache/pycache" \
  PATH="$stage/node/bin:$repo/.venv/bin:/usr/bin:/bin" LANG=C.UTF-8 \
  CM_DAEMON_SOCKET="$stage/runtime/python-tests.sock" \
  CM_AGY_STAGE="$stage" CM_AGY_BINARY="$stage/bin/1.5.21/agy" \
  CM_AGY_EVIDENCE="$stage/evidence" CM_AGY_CM_BINARY="$stage/bin/cm-daemon" \
  bash -c 'set -euo pipefail; mkdir -p "$HOME"; .venv/bin/python -m unittest discover -s tests -p test_antigravity_monitor_admission.py -v; timeout 240s node scripts/antigravity/offline-smoke.cjs' \
  2>&1 | tee -a "$stage/evidence/runtime-smoke.log"
rc=${PIPESTATUS[0]}
set -e
if [[ -f $stage/evidence/runtime-diagnostics.log ]]; then
  cat "$stage/evidence/runtime-diagnostics.log" >> "$stage/evidence/runtime-smoke.log"
fi
if (( rc != 0 )); then
  for log in "$stage/evidence/daemon.log" "$stage/evidence/fake-model.log"; do
    if [[ -f $log ]]; then
      printf '\nLog tail: %s\n' "${log##*/}" | tee -a "$stage/evidence/runtime-smoke.log"
      tail -n 35 "$log" | tee -a "$stage/evidence/runtime-smoke.log"
    fi
  done
fi
printf 'RC=%s\nEND_UTC=%s\n' "$rc" "$(date -u +%FT%TZ)" | tee -a "$stage/evidence/runtime-smoke.log"
exit "$rc"
