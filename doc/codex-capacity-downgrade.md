# Codex capacity downgrade and manual model switching

Status: implemented and validated; defaults confirmed by Swarm-Coord on 2026-12-03 at 21:34Z.
Base: `ae4af3d102397520ef3c0f9dc42c447157d8cd97` (`origin/main`). No deployment is authorized.

## Confirmed defaults

| Question | Recommended default |
|---|---|
| First downgrade | Apply on the **first scheduled capacity recovery attempt**, after the existing 60-second wait. Keep the three-attempt ceiling and 60/180/600-second backoffs measured from each failed turn. |
| Switch mechanism | Native fork with a model override through the CM-owned Codex relay; keep the pane and CM identity. Do not invent an inline `/fork --model` syntax. See transport details below. |
| Explicit or Owner launch model | No exemption based on the initial `model_source`: the Owner's capacity rule also covers an explicitly selected launch model. A **later manual model choice** is protected, as described below. |
| Automatic restoration | None. A successful turn rearms the existing recovery budget, but does not restore the old model or reset the session's starting tier. |
| Visibility | Record old/new/starting model, prior source, attempt and outcome in the receipt; set `model_source=capacity_downgrade` only after the changed model is confirmed. Include the change in the recovery notice and stopped alert. |

## Ladder and bounds

`daemon/src/models.rs` is authoritative for model identifiers, but its
`codex_choices` is explicitly a **preset shortlist**, with the default first,
not a capability ranking. Staffing supplies selection precedence and work-kind
rules; it defines no tier order. The explicit recovery ladder added there uses
the existing exact identifiers:

`gpt-6-astra > gpt-6.1-sol > gpt-6.1-terra > gpt-6-luna`.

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
refusal. A refused arm sends no `/fork`.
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
before continuing." If unchanged, name the floor, Owner lock, unknown tier or
missing launcher capability. Expose the same facts in `codex_recovery` status.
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

Implementation validation: 115 daemon recovery/model/state guards, 33 Claude
restart guards, 18 TUI guards, and 62 Python relay/state tests passed. Rust ran
through `scripts/cm-test-isolated` with a private data-disk target. Non-test
`cargo check --workspace` and compilation of every workspace test target passed.
Python runtime tests ran on booked d7 lease `4e6ac1ab-1093-4551-bd40-ee2ef5cf4e46`;
its environment was removed and the lease released. No live deployment occurred.
