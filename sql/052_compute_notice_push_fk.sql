-- Compute lease notices must not block board push retention.
--
-- board_engine.close_out deletes delivered item_pushes after the retention
-- window. compute_lease_notices.push_id referenced item_pushes with no delete
-- rule, so every close-out pass failed on the first notice still pointing at
-- an old push. The lease code reads the push only while the notice's action
-- is open (_reconcile_notices marks it done once the push is delivered), so a
-- deleted push can simply leave the notice's push_id NULL; sent_at, answered_at
-- and invalidated_at stay with the notice for the idle logic.
--
-- Idempotent: the constraint is rebuilt only when its delete rule is not
-- already SET NULL. No row-level updates.
ALTER TABLE compute_lease_notices ALTER COLUMN push_id DROP NOT NULL;

DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM pg_constraint
         WHERE conrelid = 'compute_lease_notices'::regclass
           AND conname = 'compute_lease_notices_push_id_fkey'
           AND confdeltype <> 'n'
    ) THEN
        ALTER TABLE compute_lease_notices DROP CONSTRAINT compute_lease_notices_push_id_fkey;
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
         WHERE conrelid = 'compute_lease_notices'::regclass
           AND conname = 'compute_lease_notices_push_id_fkey'
    ) THEN
        ALTER TABLE compute_lease_notices
            ADD CONSTRAINT compute_lease_notices_push_id_fkey
            FOREIGN KEY (push_id) REFERENCES item_pushes(id) ON DELETE SET NULL;
    END IF;
END $$;
