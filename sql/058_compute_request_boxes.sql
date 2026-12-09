-- Phase 2 #16: a request may name the boxes it accepts (e.g. a network allowlist reaches only d7).
ALTER TABLE compute_leases ADD COLUMN IF NOT EXISTS boxes text[];
