-- No existing lease rows are updated. Old-node receipts remain readable.
ALTER TABLE compute_leases ADD COLUMN IF NOT EXISTS checkout_bytes_freed bigint CHECK (checkout_bytes_freed >= 0);
ALTER TABLE compute_leases ADD COLUMN IF NOT EXISTS checkout_logical_bytes bigint CHECK (checkout_logical_bytes >= 0);
ALTER TABLE compute_leases ADD COLUMN IF NOT EXISTS checkout_cleanup jsonb;
ALTER TABLE compute_lease_actions ADD COLUMN IF NOT EXISTS not_before timestamptz NOT NULL DEFAULT now();
ALTER TABLE compute_lease_actions DROP CONSTRAINT IF EXISTS compute_lease_actions_kind_check;
ALTER TABLE compute_lease_actions ADD CONSTRAINT compute_lease_actions_kind_check
    CHECK (kind IN ('grant','extend','release','cleanup','idle_notice','reclaim_notice','expiry_notice'));
