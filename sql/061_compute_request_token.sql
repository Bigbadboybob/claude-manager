-- Phase 2 #92: an optional client request_token makes compute_request idempotent per owner,
-- so a call whose reply was lost (API restart, dropped connection) can be retried or looked
-- up without risking a duplicate lease. Idempotent startup migration; no row UPDATEs.
ALTER TABLE compute_leases ADD COLUMN IF NOT EXISTS request_token text;
CREATE UNIQUE INDEX IF NOT EXISTS compute_leases_owner_request_token
    ON compute_leases (owner, request_token) WHERE request_token IS NOT NULL;
