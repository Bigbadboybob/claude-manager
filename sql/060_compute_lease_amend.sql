-- Queued amendments retain their FIFO identity and an append-only field audit.
-- Idempotent startup migration; no row UPDATEs.
ALTER TABLE compute_leases ADD COLUMN IF NOT EXISTS amendments jsonb NOT NULL DEFAULT '[]'::jsonb;
