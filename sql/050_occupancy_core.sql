-- S6 C1: occupancy claims and durable member attribution for board pushes.
-- Data backfill lives in dispatch/occupancy.py behind migrations_applied.
ALTER TABLE item_pushes ADD COLUMN IF NOT EXISTS member_id TEXT;
CREATE INDEX IF NOT EXISTS item_pushes_pending_member
    ON item_pushes(member_id) WHERE delivered_at IS NULL AND member_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS occupancy_claims (
    daemon_id TEXT NOT NULL,
    request_id TEXT NOT NULL,
    actor_pid TEXT NOT NULL,
    request JSONB NOT NULL,
    response JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (daemon_id, request_id)
);
