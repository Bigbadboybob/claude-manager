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

Before a planned brain restart, CM rejects new input, key and interrupt
requests with a retryable result and waits for already accepted asynchronous
input workers. If the wait exceeds its bound, the restart is aborted and the
old brain continues. A failed PTY write is recorded as uncertain; a planned
restart may continue and preserves that per-session receipt. If the brain
crashes before the write completes, its replacement reads the unfinished
receipt as uncertain. This does not establish whether an engine processed the
input, and does not repair a partial composer. Shell input remains synchronous.
After an input-drain timeout, `daemon.health.restart_input` lists the blocked
session UIDs. An authenticated operator can use `cm-redeploy --force` (or
`force: true` on the restart RPC) to skip the input drain. If a PTY writer
still cannot quiesce, force may cross it only when every active writer is
bound to a previously persisted delivery receipt. An untracked writer still
blocks the restart. The reader safety gate remains in effect. Unfinished
accepted deliveries can become uncertain; no body is automatically replayed.
