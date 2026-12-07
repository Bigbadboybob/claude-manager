# Asynchronous input and brain restarts

`send_input` to an agent returns a `delivery_id` after writing a durable
receipt. The body is not stored in that receipt. `input_receipt(session_uid,
delivery_id)` retrieves it, subject to the usual session authorization.
`queued` and `submitting` mean that the current brain still owns the delivery.
`written` means only that the PTY body and Enter writes completed; it is not
engine confirmation. `uncertain` means the delivery may have partially or
fully reached the composer. Inspect the composer and transcript before any
retry. A quiet PTY is not evidence that Enter was missed; CM does not send a
second Enter or automatically replay an uncertain body. Initial launch prompts
also receive durable IDs, and their launch monitors report uncertainty after a
brain crash. Uncertain receipts
also appear in the target's `list_sessions` entry and are sent through the
sender's automatic monitor when it is enabled.
After inspecting the composer and transcript, a strong operator may call
`session.resolve_input_receipt` with `session_uid`, `delivery_id`, the receipt's
`expected_pid` and `expected_incarnation`, and `inspected: true`. This records
the acknowledgement and sends no input. An active delivery or PTY write job
cannot be resolved, including a write that outlived its caller's timeout.
Unresolved receipts are retained until explicitly resolved;
the session listing returns at most 100 inspected unresolved records and a
`next_cursor`. `input_uncertain(session_uid, cursor)` continues the bounded
scan; concurrent directory changes can repeat or skip entries, so restart a
scan if a stable inventory is needed. Completed PTY-write receipts expire after at least seven
days, pruned opportunistically on later input for that session. Direct lookup
of a completed delivery can therefore stop working after that retention period.

Before a planned brain restart, CM atomically seals admission of new mutating
RPCs and captures the already admitted set. New mutations receive the existing
`conflict` error with retry guidance; read-only and coordinator-exempt calls
remain available. Admission reopens if the restart aborts. CM also waits for
already accepted asynchronous input workers. If the wait exceeds its bound, the restart is aborted and the
old brain continues. A failed PTY write is recorded as uncertain; a planned
restart may continue and preserves that per-session receipt. If the brain
crashes before the write completes, its replacement reads the unfinished
receipt as uncertain. This does not establish whether an engine processed the
input, and does not repair a partial composer. Shell input remains synchronous.
After an input-drain timeout, `daemon.health.restart_input` lists the blocked
session UIDs. An authenticated operator can use `cm-redeploy --force` (or
`force: true` on the restart RPC) to skip the input drain. If the mutation barrier or a PTY writer still cannot quiesce after its
bounded wait, an explicit forced restart may cross it. The report records each
crossed dispatch's UID, method, kind and age, and each writer's UID, path,
kind, delivery ID when present and age. Receipted input remains uncertain;
unreceipted input may be lost. The reader safety gate remains in effect.

The split restart response includes an `attempt_id` for a forced attempt.
`writers_at_acceptance` is informational and is not the crossed set. The
persisted `daemon.health.restart_writer.last_forced` carries that attempt ID,
the expected new holder epoch, and two separate facts: `crossed` records
whether the old brain forced past work, while `outcome` is `pending`,
`aborted`, `committed` or `uncertain`. At startup, the new brain marks
`committed` only when its identity and executable SHA match the expected target
and target and old SHA differ. Split mode uses the holder epoch; monolith
requires the one-shot attempt ID carried through the verified re-exec and
consumed at startup. A same-image restart or mismatch is uncertain. An orphaned
monolith record without the matching attempt ID is historical and uncertain.
`current` means this brain classified the attempt at its own startup and is
the intended target: its holder epoch matches in split mode, or its consumed
attempt ID matches in monolith mode. An orphan is historical. Health exposes `outcome_read_error` while a bounded
background worker retries an unreadable report. It serves the one-time startup
classification while that worker retries persistence, and exposes
`outcome_persist_error` if all writes fail. An orphaned pending record on a
later epoch is uncertain.
This report does not replace normal post-restart health and soak checks.
Unfinished accepted deliveries can become uncertain; CM never automatically
replays their bodies.
