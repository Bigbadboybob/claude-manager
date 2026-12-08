-- Folded schedule events: archived to a file and never sent to the portal.
--
-- Every outbox event is a full-table snapshot, so only the newest pending one
-- matters for the portal's current view. With CM_COMPUTE_SCHEDULE_FOLD_DIR set,
-- the publisher archives older pending events to a JSONL file in that
-- directory and marks them delivered_at = folded_at = now(), keeping the
-- pending index small. folded_at distinguishes them from events the portal
-- acknowledged. Idempotent; no row-level updates.
ALTER TABLE compute_schedule_outbox ADD COLUMN IF NOT EXISTS folded_at timestamptz;
