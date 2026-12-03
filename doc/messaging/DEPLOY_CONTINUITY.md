# Chat through a CM deploy

Owner: “Is there a way to keep chat up when we deploy?” If a gap remains,
show a deploy notice only where an agent would otherwise encounter an error.

Recommendation (2026-12-03): first wire the existing maintenance machinery
into planned brain restarts and make its agent surface quiet and contextual.
Then add a verified persisted messaging checkpoint to reduce journal replay
from minutes to seconds. The first change explains the gap; it does not claim
to eliminate it or to queue sends that were refused.

## What the code actually does

Investigated on origin/main `39160d59`:

* `daemon/src/messaging/store.rs::Store::open` takes an exclusive nonblocking
  `flock` on `messaging.lock`. `open_locked_with_workers` initializes the
  in-memory model, then `rebuild` enumerates and sorts generation `_journal`
  files and calls `store/rebuild.rs::replay`. Journal-index compaction skips
  superseded coverage entries; it is not a snapshot of the message model.
  The model includes events, deduplication, names, membership, read cursors,
  replication receipts, and pending local messages. Afterwards it loads
  personal/task/read state and reconciles staging. Materialized JSON files
  are projections, not a ready-to-query replacement for this in-memory model.
* `daemon/src/lib.rs::run` starts `messaging::startup` before binding control
  listeners. The opener runs off the daemon/store/delivery locks, so adoption
  and control RPCs stay responsive. Installation happens after replay; sync
  waits for `messaging_registry_restored`. Chat receives `messaging_starting`
  until the store exists. Earlier synchronous startup blocked RPCs too.
  Reported host observations (~1M records / ~3 minutes; older ~2M runs taking
  10–30 minutes) explain the impact but are not a measured ETA guarantee.
* `daemon.restart` authenticates a strong operator. In split mode,
  `holder_mode::restart_brain_flow` pins and preflights the target and returns
  `accepted`. A detached thread takes the restart latch, drains mutations,
  freezes PTY writers/readers, persists checked state, arms `restart_brain`,
  then exits. The holder starts the replacement only after the old brain
  exits. Session PTYs survive; the messaging model does not. The monolithic
  `reexec::perform_reexec` follows the same drain/persist pattern before exec.
  `scripts/cm-redeploy` uses these RPCs and verifies brain epoch/generation;
  that verification is not proof that messaging replay has finished.
* `mcp_server/server.py::_chat_call` uses `_messaging_ready_call`, which retries
  only definitive startup refusals for up to 30 seconds with identical
  parameters. It eventually raises a tool error. A failed socket response
  may have committed: transport failure must never become “nothing sent.”
* `messaging/sync/transport.rs::run_client` saves connection errors and retries
  with bounded exponential backoff (up to ~30 seconds plus jitter). A hub
  restart can surface as `storage_error: failed to fill whole buffer` or a
  broken pipe. An already-open replica can persist sends to known
  conversations while offline; hub-dependent naming/new conversations and
  fresh reads cannot work through the gap. `Store::sync_status` reports the
  link state; it cannot prove the cause of a disconnect.
* Existing `daemon/src/maintenance.rs` already persists `maintenance.json`,
  replicates system-authored `cm.maintenance` events into a hub projection,
  expires old records, and decorates agent responses. However, the restart
  paths do not create/clear notices. Setting a notice currently sends native
  notifications to recent chat users, and a healthy chat call shows the
  notice too. Both are broader than Owner's requested on-error notice.

## Options for keeping chat up

| Option | Benefit | Cost / correctness constraint | Decision |
| --- | --- | --- | --- |
| Persisted checkpoint + journal tail | Fast restart on both hub and replica; bounded replay work | Must capture model, request dedup, receipts/outbox, counters, generations and cursors consistently; atomic fsync/rename, version/digest checks, fallback to full replay | Recommended follow-up |
| Old brain serves until new brain is ready | Potentially no service gap | Current holder only starts a successor after exit; exclusive writer lock prevents concurrent `Store::open`. Needs separate listening/routing, snapshot + tail catch-up, single-writer fencing and rollback ownership | Larger redesign; checkpoint first |
| Durable MCP send queue | Send can return `queued` during local replay | MCP processes restart independently and many sessions write concurrently. Need a durable bounded shared outbox, authenticated frozen request/origin, dedup across crash after commit before ack, drain receipts, failure reporting and policy for hub-dependent new DMs/names | Defer; never call a refusal “queued” |
| Read persisted projections during replay | Partial cached browsing | Authorization/membership and read cursors must be consistent with the same checkpoint. Many persisted files are projections and replay may rewrite them. Cannot acknowledge reads or claim complete history from arbitrary files | Consider checkpoint-backed, explicitly cached reads later |

Even seconds-long restarts have a socket and sync reconnect gap. A checkpoint
reduces local downtime substantially; strict uninterrupted availability needs
handoff or a separately supervised messaging service. Neither fits the smallest
change requested here.

## First step: quiet deploy-aware notices

Reuse the maintenance record/event, adding a planned-restart kind, host role,
brain instance, start time, and expected completion (~180 seconds, an estimate).
Write it durably after preflight and restart-latch acquisition, before waiting
for quiescence. Publish on the hub through the existing authenticated system
event. No broadcast or native wake is sent. The deploy script already invokes
`daemon.restart`, so it gets this behavior without a second operator action.
Direct calls get the same protection. Aborted attempts clear their own marker;
the successor clears it once messaging and registry restore are ready. A brain
instance identity prevents an old opener from clearing its own pending restart.
Expiry bounds a crash or forgotten clear; running past the ETA is labelled an
overrun, never presented as a fresh three-minute estimate.

This covers the default split/monolithic RPC deploy paths (including planned
brain rollback). The destructive `cm-redeploy --hard` legacy path does not use
this RPC; an operator can set its maintenance record explicitly. It is not a
continuity mechanism, and is outside the first implementation.

Only local startup/drain refusal or a failed hub link triggers the contextual
surface. A healthy local conversation receives no deploy notice. A replica's
normal offline send can still return its actual `pending_sync` receipt together
with a hub notice. `chat_open().sync` includes a structured explanation of the
failed link and keeps the original error as diagnostic detail. A hub marker
must have reached the replica to claim “hub restarting for deploy”; propagation
is best effort, not an acknowledgement barrier. Without evidence say “hub
restarting or unreachable.” Do not reclassify payload corruption, authorization,
or unrelated storage failures as deployment.

MCP returns a structured `temporarily_unavailable` result for a failed chat
operation during a known restart: retry delay, marker, and original request ID.
Definitive startup/drain refusals say `not_sent`; socket failures say `unknown`
and instruct retrying the identical request ID on the same daemon. Neither
returns an event ID or claims automatic delivery. Ordinary errors without
restart evidence keep their error behavior. The same result survives slim
response projection. Reads say they are unavailable rather than claiming to
have sent anything.

Example local refusal:

```json
{"status":"temporarily_unavailable","retryable":true,"retry_after_seconds":30,
 "delivery_status":"not_sent","request_id":"original-id",
 "notice":{"kind":"brain_restart","scope":"replica","started_at":"2026-12-03T21:41:00Z"},
 "message":"CM is restarting for a deploy. Nothing was sent; retry the identical request_id in about 30 seconds."}
```

## Follow-up checkpoint contract

Capture under the store's single-writer lock at journal position P, then write
a versioned, checksummed temporary checkpoint, fsync and atomically rename.
Keep the journal authoritative. Startup validates identity/generation/schema,
loads the checkpoint and replays only records after P. An invalid/missing
checkpoint falls back to the current full replay. Coverage compaction and
checkpoint retirement must agree on the earliest recoverable position; do not
delete journal data based solely on an unverified checkpoint.

Acceptance: reopen parity for sends/reads/names/membership/reactions/norms,
pending outbox and dedup after uncertain responses; crash points around fsync
and rename; incompatible checkpoint fallback; no duplicate notification/read
acknowledgement; benchmark cold and warm open on representative ~1M-record hub
and replica stores. Record actual replay and sync-ready durations before
promising a seconds-scale ETA. No production restart is needed for this slice.

## Validation and rollout

First-step Rust tests run through `scripts/cm-test-isolated` with a private
target directory: persisted marker lifecycle, abort cleanup, readiness cleanup,
stale/future/expired records, hub evidence vs generic transport failure, healthy
silence, no notifications, truthful local refusal and pending-sync behavior.
Run non-test `cargo check --workspace`. On CM hosts Python validation is static
only (`ruff`, `py_compile`); do not execute MCP Python tests here. Merge only;
deployment and live-daemon restart remain outside this assignment.

Validation on 2026-12-03: the isolated `cm-daemon` messaging unit suite passed
234 tests (5 ignored); the final targeted maintenance suite passed 17 tests.
Non-test `cargo check --workspace` passed with existing compiler warnings.
`ruff` found no new findings against the two files' baseline (26 before,
24 after); `py_compile` and `git diff --check` passed. New mocked MCP tests
cover transport uncertainty, marker validation and slim projection, but were
only compiled, not executed, under the CM-host Python restriction. No live
daemon was changed or restarted.
