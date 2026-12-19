# Session state wire contract

Codex's exact missing-continuation error has [bounded native-fork recovery](codex-continuation-recovery.md), owned by the daemon and independent of the viewer.

Contract for the staged reliable-session-state rollout. The daemon owns one
`agent_state` per session; consumers use it instead of deriving engine activity
from terminal repainting. Old daemons may omit it. Ignore unknown object keys;
an unrecognized state must be treated as `unknown`, never as idle.

## Wire shape

Live sessions carry this object on `list_sessions` and
`resolve_authorized_session`. `manifest.watch` snapshots carry
`agent_states: {session_uid: agent_state}`; updates use the existing
`Updated {uid, entry: {"agent_state": ...}}` diff. An exited tombstone may carry
only `{"state":"exited"}`; consumers must accept that shorter shape.

```text
agent_state = {
  state: working | working-background | waiting-on-human | errored |
         idle | starting | exited | unknown,
  since: unix_s,
  detail: {waiting_for?, error_kind?, parked_reason?, resumes_at?, retrying?, open_tool?,
           input_pending?, no_turn_at?, confirmed_turn_open?, dialog_visible?,
           limit_menu?: escape_sent | cleared | needs_human, limit_menu_at?},
  source: presence | hooks | relay | transcript | pty | screen,
  observed_at: unix_s,
  engine_version?: string,
  turn_seq: u64,
  latest_start_at?: unix_s,
  engine_turn_started_at?: unix_s,
  last_turn: {ended_at: unix_s | null,
              status: completed | interrupted | failed | null},
  background: {
    complete: bool, observed_at: unix_s | null,
    jobs: [{id: string, kind: shell | subagent | monitor | workflow |
                             terminal | thread,
            label: string, pid?: integer, cpu?: number,
            first_seen_at: unix_s, wakes_agent: bool}],
    crons: [{id: string, schedule: string, recurring: bool}],
    ended: [{id: string, label: string, ended_at: unix_s}]
  },
  stalled_since?: unix_s
}
```

This is schema notation: `?` means optional. Timestamps are Unix seconds
(fractional seconds allowed). `since` is the time the current state began,
not the latest poll time; while idle it is `idle_since`. `observed_at` is the
source observation time. Unobserved turn/background times are null, not zero.
`detail` is empty when no detail is known: `waiting_for`, `error_kind` and
`open_tool` are strings, `resumes_at` is Unix seconds, and `retrying` is boolean.
`cpu`, when supplied, is the engine-reported CPU percentage.

`turn_seq` increases on each new turn start (prompt submit, relay `turn/started`,
or accepted agent `send_input`); viewer navigation and drafts are not turns.
`latest_start_at` is the newest accepted input or engine start. It remains set
when a delivery hold expires: idle then describes the engine, while
`last_turn.ended_at < latest_start_at` (or no end) means that accepted input has
not completed. Old brains omit the field. A newly observed relay turn can
reconcile a fractional accepted-input timestamp to Codex's whole-second start;
an unchanged older completion never gets that allowance.

`engine_turn_started_at` is the latest engine-origin Claude prompt hook or
Codex relay turn-start edge, not CM's queued or written-input timestamp. It
does not by itself prove which prompt or recovery attempt started the turn.
`detail.dialog_visible=true` requires a valid Claude presence observation of
`dialog open` while the state is waiting on a human. The dialog's cause is
not established; absence of the field means unknown, not no dialog.
`detail.limit_menu` records what CM did about Claude's usage-limit menu at the
current turn boundary, with `limit_menu_at` (Unix seconds); it disappears when
the next turn starts. See [Claude usage-limit menu](#claude-usage-limit-menu).

Local slash commands and empty sends record a delivery without advancing
`latest_start_at` or `turn_seq`. The delivery token records actual Enter,
separately from queued input. After 15 seconds, PTY quiet and engine idle with
no observed start permit `detail.no_turn_at` (Unix seconds); it means no engine
turn was observed, not that the submitted prompt succeeded. Before this escape,
`detail.input_pending=true` holds turn consumers. Deferred/unwritten input
cannot take the escape. A real engine start cancels it. Delivery tokens survive
brain restart; input writes alone do not synthesize a foreground turn end.
`last_turn` describes the most recent ended turn, including interruption or
failure, independently of the current state. A done report remains the separate
`reported_done` signal: an idle session has not necessarily finished its work.

`background.complete=false` means enumeration is unavailable or partial; empty
lists then do not prove that nothing is running. `ended` retains the latest ten
observed job endings. `wakes_agent=false` for Codex background terminals; live
background work does not establish whether that work is still relevant to an item.

## Derivation and freshness

One pure `derive(inputs, now)` applies this precedence, highest first:

| State | Evidence |
|---|---|
| `exited` | Holder exit or tombstone. |
| `starting` | No engine report or transcript yet, within 120 seconds of spawn. |
| `unknown` | Previously valid engine source missing/invalid, PID identity mismatch, relay heartbeat older than 90 seconds, or relay backend disconnected. |
| `waiting-on-human` | Claude waiting status or permission/notification edge newer than prompt-submit/Stop; Codex pending approval, user input or elicitation in its thread tree, or waiting flags. Tool calls and auth refresh alone do not count. |
| `errored` | Claude StopFailure or timestamped synthetic transcript API failure after the last prompt-submit; Codex failed turn or system error. Cleared by the next turn start. |
| `working` | Claude busy with its main turn open (hook edges, otherwise transcript); Codex foreground active, with `retrying` detail when applicable. |
| `working-background` | Claude busy with its turn closed, or shell status; Codex foreground idle with active children or background terminals. |
| `idle` | Engine idle; `since` comes from Claude `statusUpdatedAt`, Codex turn completion, or the fallback turn-end edge. |

Legacy fallback (`source=pty` or `transcript`) covers bash, embedded Codex,
pre-upgrade relays, and Claude with no presence file ever seen after 60 seconds.
It uses PTY activity plus `semantic_idle`, yielding `working`, `idle` or
`starting` while alive. Working-to-idle transitions are debounced 1.5 seconds,
preserving the original idle time. A previously valid engine source becoming
unreadable yields `unknown`, rather than falling back to a guessed idle.

A Claude `UserPromptSubmit` hook newer than the last turn end and the presence
status edge keeps the foreground `working` even if a stale file still says
`idle`, `waiting` or `shell`. Poll time, file rewrites, and a missing `statusUpdatedAt`
are not status edges. A newer actual idle/wait status or Stop/StopFailure still
takes effect; accepted PTY input without a confirmed start retains the bounded
delivery/no-turn escape described above.

When Claude supplies `sessionId`, presence must match the bound transcript's
native conversation ID as well as the live PID/start identity. Mismatch yields
`unknown`, including cached reads after a transcript rebind; it does not adopt
another process or rebind the session. Older engines without `sessionId` retain
the process identity checks. Native background-session recovery is separate.

A stale Claude permission wait can also resolve on a **newer matching foreground
`tool_result`** in the bound main transcript. Permission hooks preserve optional
native `session_id` and `tool_use_id`; subagent, foreign-transcript and pre-spawn
hook reports are ignored. Wait hooks cannot rebind the main transcript. Exact
IDs match the waiting tool. Older hooks/status files require a visible current
turn boundary and exactly one outstanding foreground call; ambiguity stays
`waiting-on-human`. Elicitation/user-input waits are not permission waits.

The separate permission proof probes at most 256 KiB of tail and 200 complete
records; revalidating an old witness can read up to another 256 KiB before that
probe (512 KiB total worst case per sample). It requires native conversation
identity and ordered event timestamps within the
current incarnation/turn, and rejects sidechain/subagent/background/chat results.
Busy status, file growth/mtime, progress, chat and unrelated parallel tools never
clear a wait. Valid presence and PID/start identity are required; missing or
incomplete proof retains the wait. A compact file-identity/range/hash witness is
revalidated after append and brain restart, and cannot cross transcript rebinds
or process incarnations. No transcript payload is persisted in that witness.
Newer waits and real Stop/StopFailure remain authoritative. A resolved wait
transitions to `working` at the result's event time; ordinary polls preserve
`since`. This is not a completed-turn or safe-drain signal. There is currently
no trustworthy post-approval tool-start hook: an approved long-running call can
remain visibly waiting until its matching result or a real lifecycle edge.

Claude 2.1.318 permission hooks can omit `tool_use_id`. For such an id-less
permission wait only, a valid Claude status file whose status was written after
the hook as `busy` or `idle`, and is still observed so at least 10 s later, ends
the wait: a real dialog shows as `waiting` there. Exact-id waits, elicitations,
an unsettled or older status, and invalid presence keep the rules above.

`since` is already exported in full daemon/MCP `agent_state` and the TUI waiting
badge; the slim roster exposes it as `activity.since_host_clock`, separately
from `state_since_api_clock` and `observed_at_host_clock`. A poll is never a new
state transition and never updates the host `since` merely to show freshness.

The bounded Claude transcript probe can supply a missing turn boundary only
from main-conversation records carrying the bound native `sessionId` and their
own timestamps. Normal completion requires settled `turn_duration`; an assistant
`end_turn` alone can precede a blocked or continuing Stop hook and is insufficient.
A current API/auth failure can therefore yield `errored` even
without Stop or a presence timestamp; prior-turn, sidechain and foreign
conversation errors cannot supply that boundary. If an error accompanies stale
presence but its event provenance is unavailable, state is `unknown` with
`detail.error_kind=unverified_transcript_error`. Cached transcript evidence is
bound to its sampled path and revalidated on reads and launch confirmation.
A failure is dated by its own validated event, never by a later idle status or
turn-duration record. Newer hook wait, Stop and StopFailure outrank unverifiable
error hints; invalid source identity still takes precedence as `unknown`.

`detail.confirmed_turn_open=true` marks `unknown` with an unresolved actual
Claude hook start. Quiet PTY output cannot make this compatible idle or complete
an MCP idle wait. Workflow and drain remain blocked, including after 90 seconds
of source outage. A standalone transcript read cannot override that uncertainty.
Normal valid, bound presence polling can ingest a timestamped settled boundary
into `last_turn`; that or a real terminal hook clears the guard. A verified
failed turn permits drain completion. Existing ordinary workflow error semantics
are unchanged.
Ordinary unknown/legacy and synthetic-no-turn fallbacks remain unchanged.

Availability limit: when presence is missing, invalid or mismatched, a confirmed
unresolved turn stays `unknown` until the source recovers or a terminal hook
arrives. The daemon does not infer safe idle from a transcript alone in this case.

`stalled_since` overlays either working state after 15 minutes without transcript
or subagent-directory growth. It does not replace the state. `since`, `turn_seq`,
hook edges and background survive a brain restart in a daemon-side sidecar keyed
by session UID and child start time; they must not transfer to a replacement child.

## Compatibility

`pty_idle` always exposes raw PTY quietness. For engine-reported state, the legacy
`idle` boolean is `state` outside `{working, starting}`; `unknown` and fallback
retain the existing PTY boolean. `semantic_idle` remains available. Consequently `idle=true`
is a compatibility signal, not proof of true idle: new consumers must inspect
`agent_state.state`, especially for waiting, error, background work and unknown.
The board's holder-idle clock counts only `state=idle`.

## Initial prompt confirmation

For an initial Claude or Codex prompt, `mcp_start_session` returns a per-launch
`prompt_delivery` receipt. It does **not** add a top-level `submitted` field:
old MCP callers retain their existing response behavior after a brain upgrade.
The same receipt is available through `resolve_authorized_session`:

```text
{id: UUID, status: pending | confirmed | delivered | unconfirmed, submitted: bool,
 attempts: 0 | 1 | 2, confirmed_by: relay | hooks | presence | transcript | write | null,
 reason: string | null, turn_seq_before?: u64}
```

The MCP tool's default `wait=false` returns promptly after the daemon accepts
the launch, usually with a pending receipt and no top-level `submitted`. Its
auto-monitor checks that receipt on the original daemon before watching for
completion. Failed confirmation produces an uncertainty notification, not a
completion report. With `notify_on_done=false`, `read_last_turn` and
`read_session_output` expose the current receipt for inspection.
`wait=true` checks confirmation before waiting for the worker's reply. Only a
terminal receipt adds top-level `submitted`; pending does not mean failure.
Transient socket timeouts and restart conflicts retry within a 360-second poll
budget covering startup, the existing operator-quiet wait and confirmation.

A fresh engine turn edge or a new prompt record confirms submission. Claude's
new main-thread user text counts even if the engine expanded or normalized it;
sidechain, metadata and tool-result rows do not. Codex retains exact matching.
CM's own `turn_seq` increment and PTY repaint alone do not confirm. Slash commands
are `delivered` after body plus Enter (`confirmed_by=write`), without requiring a
model turn; their monitor remains armed. `turn_seq_before` captures the counter
immediately before the launch write. A blocking launch wait anchors there so
startup idle cannot stand in for the launch turn; older receipts use the fresh
session's zero counter when engine state is available.

Delivery restores the existing typing-quiet wait. Recognized terminal query
replies, mouse/focus and navigation do not count as typing; drafts and submits
still do. Confirmation gets 90 seconds **from the body write**, independently of
startup delays, with one Enter retry after ten seconds using the original
encoding. It never re-pastes the body. A human draft after the paste suppresses
the retry but does not prevent later evidence from confirming. Unrelated or
unreadable transcript activity and restart pause defer recovery while observation
continues; process replacement/exit ends it. Same-process transcript rebindings
(including repeated detector/hook corrections) defer for an observation, then
follow the new path while retaining the original write-time evidence cutoff.

`submitted=false` means confirmation failed, not proof the engine received
nothing. Inspect state/transcript before re-sending. The session and worktree
remain available; no reply wait or completed-work claim follows failure.
Successful launches use a level completion watch, retaining a first turn or done
report that finished during confirmation. Receipts are ephemeral: a daemon
restart can lose the receipt, producing an unconfirmed result explicitly labeled
unknown, not failed. Old daemons omit
these fields. Promptless and bash launches retain existing behavior. Deployment
needs the brain and complete MCP payload; callers reconnect MCP for the new
background confirmation handling.

## Producer RPC (S1)

`session.agent_report` accepts a Session caller only for its own `session_uid`;
control permission over descendants does not allow reporting their engine state.
Operator callers may report for diagnostics. Hooks must target a `claude-code`
session and snapshots a `codex` session. Reports larger than 256 KiB, unknown
kinds/events/statuses, invalid timestamps and mismatched engines are rejected.
During a brain restart the RPC returns conflict; retry the latest report.

```text
{session_uid, kind: "hook", event: UserPromptSubmit | Stop | StopFailure |
                                  PermissionRequest | Notification,
 payload: {observed_at?, prompt_id?, continuing?, transcript_path?,
           session_id?, agent_id?, tool_use_id?,
           waiting_for?, error_kind?, resumes_at?, tool_name?, notification_type?,
           source?, stop_hook_active?, last_assistant_message?, error_details?,
           background?}}

{session_uid, kind: "snapshot", epoch: UUID, seq: u64,
 snapshot: {backend_connected: bool, foreground: idle | active | systemError,
            turn_seq: u64, turn_started_at?: unix_s,
            last_turn: {ended_at: unix_s | null, status: completed | interrupted | failed | null},
            engine_version?, transcript_path?, active_flags?: [string], child_active?: bool,
            pending_requests?: [{kind: approval | user_input | elicitation |
                                       tool_call | auth_refresh, since: unix_s}],
            retrying?: bool, error_kind?, background?}}
```

Hook payloads use the normalized fields above; hook adapters translate
engine-specific fields. `observed_at` defaults to receipt time; adapters should
capture it at the event so delayed hooks retain their order. `prompt_id` suppresses
duplicate prompt submissions. Notification edges apply only to
`permission_prompt` and `elicitation_dialog`; `idle_prompt` is an idle reminder,
not a human wait, and is ignored (including old persisted idle-reminder edges).
A Stop with `continuing=true` starts another turn instead of
advertising semantic idle. Transcript rebinding retains the existing containment
check against the session's workspace.

Snapshots are complete latest values. Missing optional flags/lists mean empty;
missing background means enumeration unavailable. `backend_connected`,
`foreground`, `turn_seq` and `last_turn` are required. The relay's `turn_seq` counts
foreground starts within its epoch, even when publication coalesces start/end
notifications; it must not regress. The daemon's session counter survives relay
epochs and counts CM input plus its corresponding engine start once. A fresh UUID
starts an epoch; within it only increasing `seq` values apply. Retired epochs and
repeated/older sequence numbers are ignored. Freshness uses daemon receipt time,
not a producer-supplied heartbeat timestamp.

The response is `{ok: true, applied: bool, agent_state: ...}`. Ignored duplicates
return `applied=false` without stamping legacy activity or cancelling a done
report. Accepted turn edges also update the legacy semantic-idle clocks. Changes
to state, detail, background, turn counters, last turn or stall markers publish
manifest diffs; observation-only heartbeats do not. Read surfaces and reconnect
snapshots still return current observation times.

State publication is coalesced to the latest value per session and drained at
most eight updates per one-second tick, leaving buffer space for lifecycle
changes. The first observation after brain adoption is seeded silently; each
subscriber's initial snapshot supplies those states. Large simultaneous changes
may take several ticks to reach every viewer; direct reads are current.

The sidecar stores restart facts rather than PTY activity clocks or derived-state
caches. Periodic serialization/fsync runs outside the daemon lock, at most once
per five seconds, and unchanged records do not rewrite the file. A checked
restart flush bypasses that debounce and is ordered after any periodic write.

Producer limits: 256 recent prompt IDs (oldest evicted; event timestamps still
reject late prompts), 64 retired relay epochs, 256 bytes per ID/version/flag,
4,096 UTF-8 bytes per free-text field, 256 jobs/crons/pending requests, 16 active
flags and ten ended jobs. Oversized reports are rejected without applying them.
Retired epoch replay protection is never evicted: after 64 epoch retirements,
a further fresh epoch is refused until the session restarts; reports from the
current epoch continue to work.

## Claude hooks (S3)

The synchronous Stop hook retains its inbox drain and block/reason behavior.
It reports normalized background tasks and session crons, bounded assistant
text, `stop_hook_active` and `continuing` through `session.agent_report`. A
method-not-found, conflict (including brain restart), or invalid-params reply
enables the legacy `session.turn_ended` fallback; transport and authorization
failures do not. A partial payload missing the shared helper sends the legacy
report inline. Both paths forward the original `observed_at`; a delayed legacy
Stop cannot stamp idle over a newer prompt. A legacy Claude Stop also records its boundary in the core,
so rejected rich metadata cannot leave a hooks-only session working.
Accepted continuation reports refresh legacy activity even when
a newer engine start already opened the turn. The report is best
effort and fails open. New UserPromptSubmit, StopFailure, PermissionRequest and
Notification hooks run asynchronously and double-fork before daemon IPC. They
print nothing and make no permission decisions. Events carrying a subagent
`agent_id` are ignored because those hooks inherit the main session's CM identity.

The adapter captures observation time before reading input and translates
StopFailure `error` to `error_kind`. `source`, `stop_hook_active`, assistant text
and error details are accepted metadata; they are not retained or published in
`agent_state`. Text is bounded to 4,096 UTF-8 bytes (source/prompt ID: 256).
Prompts, tool arguments, cron prompts and notification bodies are omitted.
Background tasks become shell/subagent/monitor/workflow jobs with
`wakes_agent=true`; their stable IDs preserve `first_seen_at` across consecutive
reports. Crons carry only ID, schedule and recurrence. Missing lists, unknown
job kinds, malformed entries or truncation mark enumeration incomplete.
Lists are capped at 256 entries and reduced further if necessary to fit the
RPC size limit. Cron schedules alone do not imply running background work.

Deployment needs the brain and complete MCP payload on each session host.
The launcher loads the updated Stop script for existing sessions. The other
events are frozen in Claude's launch settings and require a new session or
A-R; reconnecting MCP alone does not install them. Presence and transcript
observation continue to support sessions with the older launch settings.

## MCP consumers (S6)

Session listings, reads, waits and monitor results expose `agent_state` and
`pty_idle` when supplied by the daemon. Status maps engine `working` to
`working`, `idle` and `working-background` to `awaiting_input`,
`waiting-on-human` to `needs_human`, and `errored`/`unknown` to their own words.
`starting`, `reported` and `exited` retain their meanings. Background results
include the engine detail and a notification caveat; `needs_human` is not done.

A turn wait returns on engine idle, error, human wait, or background work after
a recorded foreground turn end. Idle/background states with `latest_start_at`
require an end at least as new as that start; an escaped delivery hold cannot
complete a watch or return an old reply just because `turn_seq` advanced.
The bounded no-turn escape returns `completion_kind="no_turn"` and no
`last_message`; it does not trigger schema retries or satisfy `until=final`.
Monitors anchor `no_turn_at` to avoid returning the same escape twice.
Working, starting and unknown keep waiting
even when the compatibility `idle` bit is true. The single-session
`wait_for_session_idle` has a narrow exception: unknown with explicit
`pty_idle=true` returns idle with `status=unknown`, `idle_source=pty` and the
unchanged engine observation. Reply/edge monitors do not take that exception.
Explicit `source=pty` or
`transcript` observations and old daemons retain the existing transcript/PTY
path. Transcript content is still read to return messages; it cannot override
an engine working/unknown state to complete a wait.

Edge monitors anchor on `turn_seq`. Arming during `working` includes the current
turn; arming at a boundary requires a later turn. A new engine `last_turn.ended_at`
also passes an unchanged counter for older Claude sessions that lack a prompt
hook on machine-injected starts. Receipt/heartbeat timestamps never count. On a
source upgrade the current transcript is checked against the old edge once,
so the watched turn's first Stop is retained, then counters replace the baseline.
The baseline also retains its original transcript fingerprint/size for rollback
to a daemon without engine state; an unchanged old turn cannot fire the watch.
Send-and-wait captures the counter
before sending, so an old reply cannot satisfy the new request. Errors or human
waits can return without assistant text. Schema correction does not send another
prompt while the engine needs attention. `until=final` still requires an explicit
new `report_done` or exit, re-arming past interim turn boundaries.

Deploy the MCP payload and reconnect existing MCP callers for these consumer
changes. The continuation follow-up also needs the updated daemon brain.

## Daemon consumers (S7)

Continuous drain notices require engine idle or errored; final drain completion
also requires a turn end at or after `report_done`. Notice delivery requires
a turn end after the latest accepted input/start, including after an idle hold
expires, to avoid pasting onto a prompt parked in the composer. Delivered local
commands may instead use the bounded no-turn escape; ordinary unconfirmed
prompts remain protected from a second paste. Foreground/background
work, human waits and unknown initially hold the drain. Legacy sessions retain
their old checks. Both Codex relay loss and Claude unknown state permit a bounded transcript
fallback after 90 seconds. Claude requires a timestamped turn-duration or
terminal assistant record after the latest input/report and rejects newer
substantive, unknown or partial records. Its public state stays unknown.
`daemon.health.sessions_mid_turn` counts foreground and background engine work,
falling back to semantic idle only without an engine source.

The terminal-task sweep closes engine idle, errored or waiting-on-human sessions.
Legacy and unknown sessions must be PTY-quiet. Foreground/background work survives,
and continuous orchestrators/workflow participants retain their lifecycle exclusions.
It also spares any session Owner used in the last two hours and waits 15 minutes
after the task turns terminal (doc/task-worktree-cleanup.md).
Migration reports include full `agent_state`. Reconciliation hashes omit heartbeat
observation times and per-job CPU samples; state, turn and inventory changes
still invalidate the reviewed evidence. Reconciliations recorded before this
schema addition need to be recorded again once after upgrade.

Workflow `on_idle` continues to use transcript completion. The optional
`workflow_state_gate = true` in `~/.cm/daemon.toml` additionally holds transitions
while the engine is working, working-background or waiting-on-human. It defaults
**off for the initial rollout**; enable after the state soak using
`daemon.reload_config` or SIGHUP to the brain. Turning it off restores the prior
workflow behavior immediately. Prompt-delivery quietness remains independent.
These consumers require the updated brain on every session host, with no A-R.

## Codex relay (S4/S5)

`detail.parked_reason` identifies a Codex quota or account-pool hold following
a turn whose start the relay observed, including one retained across relay
restarts. A failure without an observed start retains the pre-recovery state
and wake behavior and is not eligible for the new automatic recovery paths.
The existing capacity and lost-continuation fork behavior remains unchanged.
Automatic notification and scheduled wakes
stay held during the park. A fresh matching pool probe that names the CM session
and Codex thread can authorize one marked reconciliation turn immediately. In
its absence, one bounded reconciliation probes at reset plus 1–5 minutes, or
after 15 minutes if no reset is known. Further unknown-reset probes wait 30
minutes plus jitter; quota failures share a four-attempt cap. A known reset
also sets an alert deadline at reset plus 15 minutes unless a marked turn has
succeeded. The unscoped pool probe alone cannot establish thread readiness.
`resumes_at`, when the provider supplies a parseable reset, is the local-time
reset converted to Unix seconds. An uncertain input receipt or write stops
recovery. Explicit agent `send_input` and `send_key` calls are delivered to the
PTY while the session is parked and return a `codex_quota_park` warning that
includes the park reason and timing. Delivery is immediate and does not clear
the durable park or release automatic wakes. During a claimed reconciliation,
API input and keys still wait for its receipt so they cannot race the native
submission. A marked recovery must be observed; a later correlated successful
operator turn on the parked thread also clears the park and releases held wakes.
Receipt history is checked in
bounded pages, restarting on changes; a durable input watermark continues to
fence later input after completed receipt buckets are pruned. A still-pending
reconciliation is alerted after a minute but remains eligible for admission.
For a quota failure whose start was observed, the park retains its thread, turn,
start and relay counter. A resume with the same failed turn as its newest history
entry restores that boundary; a park without this provenance stays held for an
operator. Unmatched completions follow main's behavior unless the relay has
already seen that turn start or complete before the current active turn.

The native app-server relay owns a pure thread-tree model and one ordered
snapshot publisher. It sends the latest value on changes and every 30 seconds;
daemon failures retry the newest value with bounded backoff. Disconnects report
`backend_connected=false`. Approval/input/elicitation requests stay pending until
the backend resolves them; tool calls and auth refresh do not imply human waits.
Status notifications take precedence over the older turn-event fallback.
State-model or publisher failures are contained and logged; snapshots stop while
native wake delivery and frontend forwarding continue. An old daemon without
`session.agent_report` receives ordered legacy turn edges; capability retries
back off from one to ten minutes. Optional `transcript_path` triggers the existing
ownership scan on path changes; heartbeats alone do not repeat that scan.

Input queued by CM keeps a relay session working until the relay observes a
turn start or completion at least as new as that input, for at most 15 seconds.
The bounded escape handles empty Enter, menu commands and swallowed input. A later idle heartbeat
alone cannot close the 2.5–4 second PTY delivery gap, even though CM has already
incremented the session counter. Disconnected/stale relays remain unknown.

Background terminals are polled after turn completion and every 30 seconds with
pagination. A method-not-found response disables polling; failures, incomplete
pages or unavailable support set `complete=false`. Command labels are bounded;
PID/CPU fields are included only when the backend supplies them. Disappearances
between complete enumerations enter the ten-job history. No terminal completion
wake is enabled. The thread/request model is bounded at 256 entries; exhaustion
reports unknown rather than silently dropping live evidence.
That overflow state clears when closed threads or resolved requests free capacity.

Drain completion prefers relay end evidence. Scheduler probes also consult it,
while keeping transcript account/pool errors and unclassified records as holds.
An active, stale, disconnected, waiting or background relay cannot establish
completion. Drain alone returns to the bounded transcript check after 90 seconds
of stale/disconnected relay evidence; the UI remains unknown and scheduler
recovery stays conservative. Legacy relays continue through the rollout parser, which ignores
only known bookkeeping. Unknown records still block old completion evidence.

Deployment requires the complete MCP payload and daemon code. Existing Codex
sessions need A-R to load the new relay; new sessions use it at launch.

## Claude presence reader (S2)

The daemon checks `$CLAUDE_CONFIG_DIR/sessions/<pid>.json`, or
`~/.claude/sessions/<pid>.json`, once per state tick. It requires `kind=interactive`,
the expected PID, and `procStart` matching a live process. A wrapper with no PID
file may use one unambiguous interactive descendant. Dead processes, PID reuse,
malformed files, unknown statuses and a lost previously observed source produce
`unknown`. A partial JSON write is tolerated for one tick, retaining the last
valid observation; two consecutive parse failures yield unknown. Identity
failures are immediate. Claude versions with no presence file retain the existing fallback.
Optional fields and unknown metadata such as `tempo` do not override `status`.
`statusUpdatedAt` is converted from milliseconds to wire-format Unix seconds.

Unchanged files reuse parsed data; process identity is still checked every tick.
Transcript reads are bounded and cached by path and file metadata. Busy sessions
without prompt hooks use the tail to distinguish foreground from background
work; an unreadable tail cannot prove the main turn closed. Error verdicts apply
only when presence says idle, and clear when a newer prompt replaces the error
tail. The reader recognizes synthetic API-error tags plus the existing auth and
usage-limit banners. All file/proc reads run outside the daemon registry lock.

Presence files are limited to 64 KiB; wrapper scans to 4,096 directory entries
and 64 ancestry links. An incomplete or ambiguous scan returns unknown. Existing
Claude sessions gain this source on the next brain restart; no session restart
or MCP reconnect is needed.

After input newer than `statusUpdatedAt`, an unchanged valid presence is
treated as working for up to ten seconds while async prompt delivery settles.
Repeated file observations do not end that guard. An unchanged waiting status
returns to waiting-on-human after the guard, until the engine changes status
or a matching permission-resolution proof/lifecycle edge supersedes it.

`presence_idle_enabled = true` is the default in daemon.toml. For a quick
compatibility rollback, set it to false and call `daemon.reload_config` (or send
SIGHUP to the brain). Presence sessions then return raw `pty_idle` as their
legacy `idle` boolean; `agent_state` continues to report the engine state.
The MCP workflow stuck check uses explicit `agent_state.state == "idle"` when
available, so background work, waiting and unknown are never declared stuck on
the strength of the compatibility boolean alone.

Claude 2.1.292's installed implementation registers `/compact` as a local
command, invokes PreCompact/PostCompact, and returns `shouldQuery:false` from
its compact-result dispatcher. It does not run the normal assistant-turn Stop
path; drain must not require a Stop after this local command.

## Claude usage-limit menu

After a turn fails on the weekly or 5-hour limit, Claude Code (2.1.318) opens
its own `/rate-limit-options` menu, once per reset time: "You've hit your …
limit · resets …", "What do you want to do?", options such as "Stop and wait
for limit to reset", "Wait here, then continue automatically at …" and "Switch
to usage credits", and the footer "Enter to confirm · Esc to cancel". A
session nobody watches stays on it. Escape closes it the same way as "Stop and
wait": nothing is written to the transcript and the session remains at its
failed turn. The daemon (`daemon/src/claude_limit_menu.rs`) sends that Escape
and never selects an option. Option 2 arms Claude's automatic continue, and
option 3 spends money.

It acts on a live Claude session only when all of these hold:

- Presence reports `waiting` with `waitingFor: "dialog open"`. Permission
  prompts report `permission prompt` and are never touched.
- The visible screen, rendered from the replay ring at the session's size,
  ends with the menu: the limit header, the question, the "Stop and wait"
  option and the footer within its last rows. Scrollback and transcript text
  never count. The confirmation shown after choosing option 2 ("… Press esc to
  cancel the wait") does not match, so a chosen wait is never cancelled.
- It has seen the menu for 120 seconds with the same option highlighted, and
  nobody has typed or delivered input for 120 seconds. Arrow keys do not stamp
  operator input, so moving the highlight restarts the grace instead.
- Immediately before the write, under the session writer, nothing new has been
  printed and no input has arrived.

The Escape uses the `send_key` encoding (kitty `CSI 27 u` for Claude) but its
own write, which stamps no input clock. `send_key` records operator input,
which would make limit recovery's admission refuse that session. The 10
seconds after each Escape are allowed for the menu to close. CM sends at most
three Escapes per turn boundary, 30 seconds apart; if the menu is still open
after the third, `detail.limit_menu` becomes `needs_human` (the state remains
waiting-on-human) and CM stops. A menu that closed after CM's Escape reads
`cleared`; `escape_sent` covers the check in between. When a human later closes
a menu CM gave up on, the flag is removed. Each step is logged as
`cm-daemon: Claude usage-limit menu on <uid> (<label>) …`. The record survives a
brain restart in the agent-state sidecar, so a restart does not reset the
attempt bound.

Clearing the menu does not resume the session.
[`claude_limit_recovery`](claude-account-limit-recovery.md) alone decides
that: it needs presence idle at the failed boundary, which a session with the
menu open never has. Where recovery is off,
the session simply waits at its failed turn as `errored` with
`error_kind=rate_limit`. Set `claude_limit_menu_clear = false` in `daemon.toml`
and run `daemon.reload_config` (or SIGHUP the brain) to stop new Escapes;
checks already in progress still record their outcome. Deployment needs only
the updated brain; no session restart or MCP reconnect is required.
