# Codex capacity downgrade and manual model switching

Status: rolling-window and final-attempt policy updated by Owner via Swarm-Coord on 2026-12-06.
Base: `e63b7ca12d734cbc167635306c72f5de3584103c` (`origin/main`). Activation follows the approved deployment workflow after validation and merge.

## Confirmed defaults

| Question | Recommended default |
|---|---|
| First downgrade | Fork on the same model by default. Downgrade when the current capacity failure has **at least two earlier capacity failures in the preceding 1800 seconds whose same-model recovery forks were verified**. On the last budget attempt, also downgrade whenever an eligible candidate exists and an earlier verified same-model fork in this episode has failed, even outside the rolling window. Successful turns between failures do not reset the window, but do rearm the episode. Keep the existing three-attempt ceiling, rearming, 20/180/600-second backoffs, cancellation and uncertain-write handling. |
| Switch mechanism | Native fork with a model override through the CM-owned Codex relay; keep the pane and CM identity. Do not invent an inline `/fork --model` syntax. See transport details below. |
| Explicit or Owner launch model | No exemption based on the initial `model_source`: the Owner's capacity rule also covers an explicitly selected launch model. A **later manual model choice** is protected, as described below. |
| Automatic restoration | None. A successful turn rearms the existing recovery budget, but does not restore the old model, reset the session's starting tier, or clear the rolling capacity-failure window. |
| Visibility | Record old/new/starting model, prior source, attempt and outcome in the receipt; set `model_source=capacity_downgrade` only after the changed model is confirmed. Include the change in the recovery notice and stopped alert. |

## Ladder and bounds

`daemon/src/models.rs` is authoritative for model identifiers, but its
`codex_choices` is explicitly a **preset shortlist**, with the default first,
not a capability ranking. Staffing supplies selection precedence and work-kind
rules; it defines no tier order. The explicit recovery ladder added there uses
the existing exact identifiers:

`gpt-6.3-astra > gpt-6.1-sol > gpt-6.1-terra > gpt-6-luna`.
The older `gpt-6-astra` and `gpt-6.2-astra` IDs are recognized at the
same top tier for existing sessions.

Use increasing integer ranks from Luna upward. For current models above Terra:

`candidate = max(current_rank - 1, starting_rank - 1, terra_rank)`.

Change only when the candidate is strictly below the current rank. Terra and
Luna are unchanged; never upgrade an already lower manual choice. An Astra-start
session can reach Sol, but never Terra through capacity recovery; a Sol-start
session can reach Terra. Further attempts and later episodes retain that floor.
Unknown/custom identifiers remain valid session models: skip automatic model
changes, record why, and retain bounded same-model recovery rather than guess a
tier. This includes an original starting model from another engine after an
engine handoff.

## Persisted identity and evidence

Add optional `starting_model` alongside `model` on the live session, launch and
restore carriers, manifest and exited tombstone. Fresh agent spawns set it from
the resolved model. Preserve it unchanged through revive, restore, native and
CM forks, handoff (including engine changes), rollback and daemon restart. Read
legacy records as `starting_model.or(current_model)`; do not rewrite old rows
just to backfill. Shells retain no model.

Retain downgrade history across receipt rearming and later attempts, including
the source/target thread, requested and confirmed model, old `model_source`,
starting model, attempt/time and submitted/confirmed/uncertain outcome. Preserve
`capacity_downgrade` provenance through ordinary respawns instead of erasing it
to `recorded`. A claimed command is not proof that the model changed.

Keep a per-session rolling capacity-failure log in the recovery receipt across
successful-turn rearming and brain restarts. Each entry records `failure_at`,
the source transcript, and whether its same-model fork was verified by ancestry
to a new target transcript. Cancelled, uncertain and unsubmitted recoveries do
not count unless their fork is subsequently verified. The current recovery is
eligible for a rolling-window model override if at least two **earlier** verified entries
fall within 1800 seconds measured back from its own `failure_at`, rather than
from the later retry time. Age out older entries when evaluating a new capacity
failure. Clear the log only after a downgrade is actually confirmed; preserve
the counted failure times in that receipt to explain the decision. An unavailable
launcher, refused arm or unconfirmed model change does not clear the window.
On the last budget attempt, a verified same-model fork into the currently failed
thread also qualifies for a downgrade even if its failure aged out of the window.
Persist `capacity_final_attempt_downgrade` so a provably unwritten cancellation
retains this decision. A successful turn rearms the episode and clears this
fallback's eligibility; rolling history alone does not make attempt one a final
retry. Candidate and manual-choice bounds remain unchanged.

The bounds use named constants `CAPACITY_FAILURE_WINDOW_SECS` and
`CAPACITY_FAILURES_FOR_DOWNGRADE` in `daemon/src/codex_recovery.rs`.

## Transport and older launchers

Official [Codex commands](https://learn.chatgpt.com/docs/developer-commands?surface=cli)
support `/model <model>` in an existing conversation. Installed CLI 0.165.0 also
supports `codex fork <id> -m <model>`. However, CM's
`mcp_server/native_codex.py::apply_launch_model` currently reasserts the original
launch model on every `thread/fork`; `/model` followed by `/fork` alone is not a
reliable implementation.

The implementation extends the existing authenticated relay control connection with a
receipt-bound, one-use fork-model override for the exact process incarnation,
source thread and failed turn. The daemon persists the claim, arms that override,
then submits its existing guarded native `/fork`. The relay applies the override
after its launch pin, verifies the fork reply's model, updates its live model
pin, and reports the acknowledged new thread/model. Preserve reasoning effort.
Only then persist the session's current model/source and queue the continue
notice. Keep existing draft/input, background, keyboard and lifecycle guards;
never replay an uncertain fork or create a second app-server writer.

The model-override control capability is version 2. The daemon retains its
accepted-input `turn_seq` for the PTY guard and separately captures the relay's
raw `relay_turn_seq`, bound to the same transcript and failed-turn identity.
The relay checks its raw counter; submission evidence must match both counters
and the failure time. Version-4 recovery receipts preserve both requested
counters, the refusal reason, and the relay's observed counter on a boundary
refusal. Version-5 receipts add the persistent rolling-window history and its
decision evidence. A refused arm sends no `/fork`.
The daemon uses exact JSON float parsing so the relay's failure timestamp
survives the Rust/Python round trip without a one-ULP identity change; the
failure-time equality guard remains exact.

An old launcher cannot be modified by installing a new MCP payload. If the
control capability is absent or still version 1, retain the existing bounded same-model recovery,
record `downgrade_unavailable`, and explain that a subsequent normal
restart/resume is needed to load the new launcher. Never report a downgrade that
was not applied. This therefore needs daemon **and launcher** rollout later;
this task will merge code only, without restarting or changing live sessions.

## Manual model choice: Owner's corrected rule

**Switching to another model must be possible wherever A-R/revive is possible.**
For a same-engine, different-model `session.handoff` or A-e request, keep the
gentle safe-boundary path when idle. Otherwise use the existing A-R-style
restart/preflight/interrupt path with the model override, preserving UID, label,
task, workspace and resumed conversation. Apply the same A-R exclusions for
workflow and scheduler-owned continuous sessions, and the same background-work
and interruption semantics. This supersedes the narrower proposal to admit
only clean `serverOverloaded`/`previous_response_not_found` failures; do not
generally relax rotation's boundary rules. Busy Codex restarts leave the resumed
conversation ready for Owner input, without requiring a successful provider turn
or rolling back the selected model on a provider error. Busy Claude model changes
reuse A-R's native background preflight, stop/proof sequence and guarded revive.
Exited rows use the revive composer with the selected model; the viewer supplies
its retained row when the daemon lacks it. A-e must say: **"Busy session: changing
the model restarts it in place and interrupts current work, as A-R does."**

Serialize admission with recovery's `in_progress`/`Permit` and lifecycle holds.
If a fork is already claimed, return **"Recovery fork in progress; retry in Ns"**
with its remaining bounded bind deadline; do not cancel or replay uncertain
writes. A queued manual model choice prevents a later recovery admission.

A persisted `capacity_downgrade_owner_locked` flag, initially false, is
set when an explicit manual model selection is accepted (including an explicit
MCP handoff selection). Carry it through forks, respawns and tombstones. It
blocks future automatic model changes for that session lineage, including after
success/restart, while allowing the existing same-model recovery. Model/source
changes still commit only when the manual switch succeeds. An effort-only
change does not set this flag. Initial explicit spawn models remain eligible.

## Status and validation

Continue notice: "Capacity recovery attempt N/3: model A → B (started on S).
Conversation retained; this model change persists. Reconcile prior side effects
before continuing. Window: two earlier verified same-model capacity forks in
the 1800 seconds before this failure (failure times: ...); window cleared after
the confirmed downgrade." If unchanged, report the counted earlier failures
and their times, the threshold of two, and the window/floor/Owner-lock/unknown-tier
or missing-launcher reason. Expose the same facts in `codex_recovery` status.
Keep the existing final Owner alert after exhaustion/uncertain binding, adding
current/starting model, downgrade history and the stop reason. Do not add
per-attempt Owner alerts.

Tests must cover the rank matrix, fixed starting floor across episodes,
Terra/Luna/custom models, legacy read backfill, provenance and all persistence
paths, confirmed versus uncertain/duplicate relay commands, unchanged retry
budgets, and manual model switching in every A-R-eligible state. Include races
in both admission orders, the Owner lock, and A-e's busy-restart explanation.
Run Rust tests via `scripts/cm-test-isolated` with a labelled private data-disk
target, plus non-test `cargo check --workspace` before merging. Python checks on
CM hosts remain limited to ruff, py_compile and the pyclosure_git walker; any
needed Python runtime/integration validation must use a booked build/test box.

Window-policy regressions cover three failures inside thirty minutes with
successful turns between them, the UnitLease-Node 17:53/18:12/18:19/18:31 timeline,
a last-attempt downgrade after older failures age out, a cancelled last attempt
retaining its downgrade decision, a cancelled fork that must not count, persistence across a restart, age measured
from failure time instead of delayed retry time, and the existing ladder/floor
and manual-choice guards. These rules do not add retries: the thirty-second
unbound-fork stop and never-replay policy remain in place.

Implementation validation: 115 daemon recovery/model/state guards, 33 Claude
restart guards, 18 TUI guards, and 62 Python relay/state tests passed. Rust ran
through `scripts/cm-test-isolated` with a private data-disk target. Non-test
`cargo check --workspace` and compilation of every workspace test target passed.
Python runtime tests ran on booked d7 lease `4e6ac1ab-1093-4551-bd40-ee2ef5cf4e46`;
its environment was removed and the lease released. No live deployment occurred.
