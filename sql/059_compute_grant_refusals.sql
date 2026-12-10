-- Refusals follow a request across fresh lease IDs after a disk-low requeue.
-- Rerunnable; existing leases start with no carried refusals.
ALTER TABLE compute_leases ADD COLUMN IF NOT EXISTS grant_refusals integer NOT NULL DEFAULT 0
    CHECK (grant_refusals >= 0);
-- Holders may still address any older ID after a request changes identity.
ALTER TABLE compute_leases ADD COLUMN IF NOT EXISTS replaced_by uuid REFERENCES compute_leases(id);
-- NULL means no captured placement (e.g. a pre-migration grant); an explicit
-- {"affinity": null, ...} snapshot means there was no prior workspace affinity.
ALTER TABLE compute_leases ADD COLUMN IF NOT EXISTS iteration_placement_snapshot jsonb;
