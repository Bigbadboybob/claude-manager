# Chat through a CM deploy

Owner: “Is there a way to keep chat up when we deploy?” If a gap remains,
show a deploy notice only where an agent would otherwise encounter an error.

Recommendation (2026-12-03): use quiet contextual maintenance notices together
with a verified persisted messaging checkpoint. The notices landed in
`dd2bf39b`; the checkpoint implementation is described below. A disposable
1M-publication release fixture reduced store startup from 222.82 to 18.94
seconds, with a separate 15.07-second checkpoint write before exit. A gap
remains; refused sends are not claimed to be queued.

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

## Checkpoint contract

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

## Checkpoint implementation (Owner follow-up, 2026-12-03)

Use one optional versioned binary checkpoint at
`messages/main/_replication/startup-checkpoint.bin`. It is a cache of a
durable prefix, never a reason to delete journal or immutable event files.
The cache includes the reduced message model and indexes, rather than just
packing old journal JSON together and replaying all its reducers again.

The fixed header identifies the format/schema, source space metadata digest,
payload length, section boundaries and SHA-256. The payload is streamed
MessagePack through serde, with model metadata and up to eight event sections
decoded by bounded workers using independent offsets on the verified inode:
retained publications with their positions, arrival times and original event
digests; reduced identity/channel/membership/DM/norms state; request dedup;
replication receipts, rejections, host directory, coverage and transport marks;
logical/local counters; conversation/read/reaction indexes. Ephemeral locks,
file descriptors, search workers, sockets, connected/error state and daemon
authority are reconstructed. Participant-owned state, task bindings, read
sidecars and owner snapshots are reloaded from their current files after the
prefix; checkpoint age must never roll those back.

Save the cache under the existing single-writer lock after restart quiescence,
before PTY freezes. Stream borrowed state to a mode-0600 temporary file, enforce
a size limit, fsync, and atomically rename plus fsync the containing directory.
Do not clone the entire live model or require an additional in-memory encoded
copy. Buffer encoded writes before hashing, avoiding a hash update for each
small scalar. The previous cache remains until atomic replacement; a failed
write never installs a partial payload. Cache failure logs but does not
damage the journal or mark an otherwise healthy messaging store read-only.
There is one current cache and at most one temporary replacement. An older
binary ignores the extra file and continues full journal recovery.

On open, validate header/version/source identity and a journal anchor at the
checkpoint's final position. Hash the bounded payload before deserializing it
so a corrupt length prefix cannot drive the decoder's allocations. Decode a
candidate and install it only after integrity/shape checks. Enumerate/sort
journal filenames and replay only positions above the checkpoint through the
existing checked replay code. Filename processing remains proportional to the
retained journal tree. Merge the current coverage sidecar
without allowing a sidecar older than the cached prefix to overwrite it.
Unsupported, missing, truncated, mismatched or corrupt caches fall back to a
pristine full replay with a diagnostic in the startup report. Corruption in
the authoritative tail remains an ordinary degraded-store error.

The current orphan reconciliation builds every retained event path and walks
every event directory before readiness. On a valid checkpoint path, move that
housekeeping off the readiness gate: a bounded background sweep reads directory
entries outside the store lock and checks/moves batches under the writer lock.
Unknown files never enter the message model; a concurrent committed publication
is checked against the current index before any move. Missing/corrupt cache
fallback keeps synchronous reconciliation. This preserves orphan custody
without paying a million-file sweep before chat is usable. Existing recovery
migrations/projections still run; timings must cover the entire open.

For the hub reconnect gap, retain normal exponential backoff for sustained
outages and authorization/configuration failures. After a previously healthy
connection drops with a transport error, use a bounded short reconnect window
(2-second retries for up to 30 seconds), then return to existing backoff. A
new connection that has processed a valid sync page resets failure history;
repeated failed handshakes cannot
extend the short window indefinitely. No send is resubmitted under a new ID,
and the existing coverage cursor/outbox resume protocol remains authoritative.

The initial 5–15-second startup target was optimistic at the 1M-publication
stress scale. Measured release-fixture expectations are **about 19 seconds
to open the checkpoint plus about 15 seconds to write it before exit**;
allow another 0–2.5 seconds of reconnect backoff once the hub is ready. These
are store-phase measurements, not an operational deploy ETA. Preflight,
holder/adoption and other daemon startup work are outside the fixture.
A corrupt cache still takes full-replay time. The first deployment of this
code starts without a cache; subsequent planned restarts write one before
exit. An older cache remains useful after an unexpected crash, with its longer
journal tail. No production restart is authorized here.

Release measurements on disposable, warm filesystem fixtures:

| Synthetic publications | Full store open | Checkpoint write | Checkpoint open | Cache size |
| --- | ---: | ---: | ---: | ---: |
| 100,000, parallel decoder | 8.64 s | 2.72 s | 1.80 s | 223,057,429 B |
| 1,000,000, final buffered writer | 222.82 s | 15.07 s | 18.94 s | 2,243,557,471 B (2.09 GiB) |

The 1M fixture has five bootstrap publications and no replay tail. The cache
verification/decoding phase took 11.49 s; filename processing took roughly
another 5.9 s, sidecar loading 0.7 s and recovery/projection 0.9 s. Combined
write plus replacement-store startup is about 34.01 s, rather than presenting
only the faster new-process load. This fixture establishes an 11.8x startup
improvement, not zero downtime or production tail latency. The 100k row
predates the final writer buffering change. Synthetic source files are deleted
at test teardown; no live chat was read or copied for the fixture.

Disk evidence: read-only metadata on this cm-sessions host reports 7.1 GiB for
the live messaging tree and 278 GiB free on the 1 TiB home volume. Those are
allocated filesystem bytes, including tiny-file overhead, not payload bytes.
Expect roughly 0.5–2.5 GiB for a 1M-record cache, subject to event/metadata mix;
measure a representative fixture before relying on that estimate. Bound one
cache at 4 GiB (8 GiB worst case during atomic replacement) and retain all
original files. This is deliberate disk duplication for restart speed, not
disk reclamation. Stream IO limits memory duplication; decoded steady-state
memory remains proportional to retained history.

Risks and gates: omitted durable fields can lose dedup/receipts/read state;
explicit schema versioning plus full-model reopen parity tests guard this.
Silent cache corruption, partial writes and schema skew must exercise fallback.
Tail replay must preserve outbox/acknowledgement ordering and coverage marks.
Background orphan sweeping must never quarantine an in-flight committed event.
Disk-full/size-limit errors must leave the prior cache usable. A slower-than-
expected benchmark is reported honestly and attributed before rollout.

A valid cache verifies its own payload and final journal anchor, rather than
rehashing every original prefix file. That IO saving is intentional: recovery
trusts the durable prefix copy. Full-replay fallback validates the original
history again; checked tail replay validates every new record as before.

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

Checkpoint follow-up validation: the final isolated release messaging suite
passed 241 tests (6 ignored, including the explicit timing probe). The
final release checkpoint run passed all 6 cases, including the 1M-publication
probe, corruption/version/source fallback, failed atomic replacement, current
sidecars and orphan custody. The same suite exercises checkpointed offline
send/receipt recovery and bounded reconnect backoff. Final non-test
`cargo check --workspace` and `git diff --check` passed. This follow-up changes
Rust and documentation only; no Python runtime tests, live-daemon restart or
deployment was performed.
