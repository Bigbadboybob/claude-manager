# Asynchronous input and brain restarts

`send_input` to an agent returns a `delivery_id` after writing a durable
receipt. The body is not stored in that receipt. `input_receipt(session_uid,
delivery_id)` retrieves it, subject to the usual session authorization.
`queued` and `submitting` mean that the current brain still owns the delivery.
`written` means only that the PTY body and Enter writes completed; it is not
engine confirmation. `uncertain` means the delivery may have partially or
fully reached the composer. Inspect the composer and transcript before any
retry. CM never automatically replays an uncertain body. Uncertain receipts
also appear in the target's `list_sessions` entry and are sent through the
sender's automatic monitor when it is enabled.

Before a planned brain restart, CM rejects new input, key and interrupt
requests with a retryable result and waits for already accepted asynchronous
input workers. If the wait exceeds its bound, the restart is aborted and the
old brain continues. A failed PTY write is recorded as uncertain; a planned
restart may continue and preserves that per-session receipt. If the brain
crashes before the write completes, its replacement reads the unfinished
receipt as uncertain. This does not establish whether an engine processed the
input, and does not repair a partial composer. Shell input remains synchronous.
