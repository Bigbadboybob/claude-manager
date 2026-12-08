# Messaging journal fold

The replica journal fold groups committed journal records and replication
decisions into a versioned, checksummed archive and receipt checkpoint. A
periodic startup checkpoint stores the reduced model and immutable event prefix
so an open can load settled state and replay the remaining tail. The archive
retains the original journal bytes for recovery. Event files remain in their
existing locations.

The worker checks every five minutes and, after a successful fold, waits at
least 30 minutes before the next fold. A settled checkpoint is due every six
hours by default, or when 100,000 journal positions accumulate beyond the last
checkpoint. Configure these with `[messaging] journal_fold_interval_secs` and
`journal_fold_tail_records` (the interval is clamped to at least five minutes).
If no checkpoint is available, the first check attempts one. The worker does
not queue behind a held store lock and defers when any messaging RPC has been
in flight for at least one second; this conservative guard includes reads and
requests waiting at the delivery gate. A busy capture is retried at the next
check. Requests arriving after capture begins can still wait for it.

Model capture holds the messaging store lock; event serialization copies
bounded chunks under the lock and writes them outside it. Logs report capture
lock time, model size, and total duration. A capture can be skipped if the
store changes, is degraded, has an uncommitted ingest page, or the checkpoint
exceeds its bounds. Other failures back off for 30 minutes. Failed optional
checkpoints leave the previous checkpoint, journal and fold usable.

## Staged compatibility and rollback

`[messaging] journal_fold_delete` defaults to `false`. In that mode the
original journal files stay present, so an older brain can rebuild them after
an automatic rollback. The open-time improvement can be deployed first; the
inode reduction requires a later, separate rollout. While originals remain,
open still enumerates their directory entries even when it skips their contents;
its metadata scan is not proportional solely to the unfolded tail.

Do not enable `journal_fold_delete` until **every automatic rollback target**
can read this fold format. With deletion enabled, old brains that ignore the
fold cannot reconstruct removed records. The fold guard and space marker are
published durably before any deletion, and a fold-aware brain fails closed if
a required archive or receipt checkpoint is missing or corrupt. A newer brain
can replay the fold if a disposable startup checkpoint is unavailable.
Before deletion, the worker compares a digest of all retained publications and
decisions against the archive. It refuses deletion if they differ, including
when a startup checkpoint had hidden a missing original journal record. The
digest capture holds the store lock. The worker also checks archived ordering,
receipts and referenced event bytes outside the lock. Both the lock hold and
the full verification cost must be measured before enabling the later deletion
rollout.

Fold publication, marker sync and deletion run without the messaging store
mutex. A separate nonblocking fold lock serializes publishers with store
installation and coordinator handoff; these operations can return busy and be
retried. A duplicate of the writer lock pins the original store across the
unlocked publication so it cannot be reopened while its files are changing.

Handoff preparation refuses while a fold is in progress. It also returns
`fold_handoff_unsupported` after fold deletion has made the fold required:
current handoff seeds contain only original journal files. Fold-aware seeding
is a separate stage-two change. The offline restoration below can restore the
original journal before a handoff if needed.

For an offline safety restore, stop the messaging writer and run the fold-aware
binary with the CM state root:

```sh
cm-daemon --messaging-fold-rehydrate "$HOME/.cm"
```

The command takes the messaging writer lock, verifies the archive, restores
missing original bytes without overwriting conflicting files, and clears the
required-fold marker only after a complete restore. It can be retried after an
interruption. This is a safety net; automatic rollback must not depend on it.
Leave deletion disabled until the rollback fleet is ready.

Messaging changes deploy hub-first: update cm-manager and wait for messaging
sync before updating replicas. This document describes compatibility and
recovery; it does not authorize an installation or restart.
