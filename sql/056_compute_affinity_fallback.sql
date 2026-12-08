-- Iteration pins that wait too long fall back to any box (EP-LEASE-AFFINITY-WAIT-600-1208).
--
-- pin_strict: the request opted out of the fallback and keeps waiting for its
-- warm box. affinity_fallback: set when the scheduler unpinned a queued request
-- after policy.affinity_wait_max_seconds: {from_box, waited_s, to_box, at}.
-- Idempotent; no row-level updates.
ALTER TABLE compute_leases ADD COLUMN IF NOT EXISTS pin_strict boolean NOT NULL DEFAULT false;
ALTER TABLE compute_leases ADD COLUMN IF NOT EXISTS affinity_fallback jsonb;
