-- Refusals follow a request across fresh lease IDs after a disk-low requeue.
-- Rerunnable; existing leases start with no carried refusals.
ALTER TABLE compute_leases ADD COLUMN IF NOT EXISTS grant_refusals integer NOT NULL DEFAULT 0
    CHECK (grant_refusals >= 0);
