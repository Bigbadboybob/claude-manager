# Staffing policy

Owner's engine guidance is one versioned policy for the organization served by
the planning API. `ping().staffing` returns its version, readable digest, rules,
default and preference. `staffing.get` exposes the same cached snapshot to the
TUI/operator. Staffing selection for spawn and ping never waits for the planning
API; existing launch work such as task creation and prompt/model lookup still
uses that API.

`start_session(label="investigate", work_kind="math")` selects the engine from
the policy. Hints are `math`, `design`, `architecture`, `metric`, `coding`,
`fanout` and `busywork`. Precedence is explicit `type` or `model`, strong
preference, matching work rule, lean preference, default. An unrecognized
explicit model requires an explicit type; a type/model mismatch retains the
normal validation error. The initial policy uses Codex for
math/design/architecture/metrics, Claude for coding/fan-out, Codex Luna
(`gpt-6-luna`) for busywork, and Codex as the default. No temporary preference
is seeded.

Rules accept the legacy engine string or `{engine, model?}`. For example,
`"busywork": {"engine":"codex", "model":"gpt-6-luna"}` lets
`start_session(label="rename-files", work_kind="busywork")` use Luna when the
selected engine is Codex. Model precedence is **explicit spawn model → task or
inherited task default → matching work-rule model → host default**. A task
default that overrides a different rule model returns a `staffing_note`. A task
model incompatible with the selected engine falls through to the rule model.
Rule models apply only to their engine: a strong Codex preference still allows a
Codex busywork rule to choose Luna, while a Claude override skips that model
and returns a `staffing_note` explaining the engine mismatch (including when
a strong preference or explicit type/model selects Claude).
Effort resolution stays explicit → task → host. `model_source=staffing_rule`
records a rule selection; a choice made after a task lookup timeout remains pinned on respawn.

An explicit choice is respected. A result includes `staffing_version` and, when
the choice opposes the policy or current preference, a one-line `staffing_note`
stating the precedence. Native forks retain the source engine and return a note
instead of switching engines. Shell sessions are outside the agent-engine
policy. The later `hire` tool can use the same policy resolver when S6 adds it.

**F9 → Staffing policy** edits the default, each rule, and an optional
preference with strength, reason and optional RFC3339 expiry. Blank expiry means
no expiry. Tab or arrows select fields; left/right cycles engines (rules can be
unset), and text is typed into model/reason/expiry. Blank rule model keeps
task/host defaults. Enter saves centrally; Esc returns; Ctrl+r reloads and
discards edits. A failed save leaves the draft visible. Concurrent edits are
refused with a version conflict; reload before retrying. A-n and A-s
preselect from the latest cached policy when their forms open; later updates do
not change a user's selection in an already-open form.

**F9 → Staffing guide** (`g`) is a read-only view of the cached policy, with
its model guidance, version, last update and cache freshness; agents can also
inspect the same policy through `start_session(work_kind=...)` and `ping().staffing`.

Operators can also use `scripts/cm-op staffing.get '{"refresh":true}'`, followed
by `scripts/cm-op staffing.set` with a JSON object containing `expected_version`
and `policy`. The policy has `default_engine`, a `rules` object, and
`preference` (null, or `{engine,strength,reason,expires_at}`). Engines use
`codex` or `claude-code`; strength is `strong` or `lean`. A null or omitted
`expires_at` keeps the preference active indefinitely; a dated expiry must
include a timezone. Only authenticated Operators can edit, including when an
agent has global session permissions. The API trusts the authenticated daemon's
Owner stamp, as it does board actors.

Daemons fetch `/staffing` in the background every 30 seconds and persist the
last policy and recent spawners in `<CM root>/staffing-v2.json`. They also write
`staffing.json` for old brains: indefinite expiry becomes `9999-12-31T23:59:59Z`,
rules become engine strings, and busywork is omitted. Both cache readers map
exactly that timestamp back to no expiry before exposing the policy. Rollback
therefore keeps the preference and supported engine rules. New brains prefer the full file at
equal versions, accept a newer legacy policy, and merge spawner checkpoints from
both files. Loading an older single-file cache writes both formats; an
equal-version API refresh restores full fields after falling back to the legacy
copy. An API outage keeps that policy across restarts. With no cached policy,
launches use today's Codex default. Expiry is checked at selection time, so an offline cache cannot keep
an expired preference active. A new policy version sends one durable native
notice to live sessions that launched/forked anything within the last three
days. Notice IDs and delivery checkpoints prevent duplicate notices on retry.

The current planning deployment represents a single organization, stored under
the stable `default` org key, independent of projects/teams. Future explicit
org IDs can replace that key without changing launch selection. The database
migration seeds the initial policy once and never overwrites Owner edits.

Deployment requires the API migration/routes, both brains and the MCP payload,
plus the laptop TUI for the editor/defaults. Deploy the API before the consumers;
old daemons need explicit `type`. No holder upgrade or session respawn is needed
for daemon-side selection. The `orchestrate-swarm` skill's engine checklist must
point to `ping().staffing` when the coordinator deploys the updated guidance.

For the optional-expiry/rule-model update, deploy the API, brains and TUI before
saving null expiry or model-bearing/busywork rules: older consumers cannot parse
these shapes and retain their last cached policy. Existing engine-only rules and
dated preferences remain readable by the new code. Migration 026's seed is for
new organizations only; it never changes an existing Owner policy. After
rollout, read the latest policy/version and CAS-save the desired changes (for
the current Owner instruction, clear the temporary 2099 expiry to null and add
the busywork/Luna rule), preserving every other setting. This lane does not
update the live policy or deploy consumers.
