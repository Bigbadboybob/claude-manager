#!/bin/bash
# One-shot: clear a compute box quarantine and enable it through the executor
# enable endpoint (clear_quarantine=true). EP-REGEN1B-CLEAR-1208 allowed this
# ONCE, for regen1b only; the next clear uses the operator route (Phase 2).
#
# Run it only inside the executor unit's own environment, so the API token is
# never read, printed or passed on a command line:
#   systemd-run --user --wait --pipe --quiet \
#     -p EnvironmentFile=%h/.config/cm-compute-executor/environment \
#     scripts/compute-clear-quarantine-once.sh regen1b
#
# The token goes into the request from the environment through a bash builtin
# (printf) and a process substitution, so it is in no argv. No set -x, no curl
# -v, no environment dump. Output: the drain-check summary, the API reply
# filtered to {enabled, box} (EP-REGEN1B-CLEAR-1208.x1) and the HTTP status.
# Run only after compute_status shows the box with 0 occupied slots: a
# rebooted node can pass drain-check while a DB release is still pending.
set -euo pipefail
set +x
BOX=${1:?usage: compute-clear-quarantine-once.sh <box>}
: "${CM_API_URL:?CM_API_URL missing from the executor environment}"
: "${CM_API_TOKEN:?CM_API_TOKEN missing from the executor environment}"
CONFIG=${CM_COMPUTE_EXECUTOR_CONFIG:-$HOME/.config/cm-compute-executor/config.json}

mapfile -t ARGV < <(jq -r --arg b "$BOX" '.routes[$b].argv // empty | .[]' "$CONFIG")
[ "${#ARGV[@]}" -gt 0 ] || { echo "no gcloud route for $BOX in $CONFIG"; exit 2; }

EV=$(timeout 120 "${ARGV[@]}" --command 'sudo -n /usr/local/bin/cm-lease drain-check' 2>/dev/null) || true
SUMMARY=$(printf '%s' "$EV" | jq -c '{drained, max_slots, max_duration_seconds}' 2>/dev/null || echo '"unparseable"')
echo "drain-check $BOX: $SUMMARY"
printf '%s' "$EV" | jq -e '.drained == true and (.max_slots | type == "number")
    and (.max_duration_seconds | type == "number")' >/dev/null \
  || { echo "refused: node not drained or evidence invalid"; exit 3; }

BODY=$(printf '%s' "$EV" | jq -c --arg b "$BOX" '{box: $b, local_drained: true, node_drained: true,
    node_max_slots: .max_slots, node_max_duration_seconds: .max_duration_seconds, clear_quarantine: true}')
RESP=$(curl -sS -X POST "${CM_API_URL%/}/compute/executor/enable" \
  -H @<(printf 'Authorization: Bearer %s\n' "$CM_API_TOKEN") \
  -H 'Content-Type: application/json' --data "$BODY" -w '\n%{http_code}')
CODE=${RESP##*$'\n'}
printf '%s' "${RESP%$'\n'*}" | jq -c '{enabled, box}' 2>/dev/null || echo '{"enabled":null,"box":null}'
echo "http $CODE"
