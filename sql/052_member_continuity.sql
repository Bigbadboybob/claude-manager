-- C3 is independently default-off. No data rewrite or behavioral trigger.
ALTER TABLE item_pushes ADD COLUMN IF NOT EXISTS item_id BIGINT REFERENCES items(id) ON DELETE SET NULL;
CREATE TABLE IF NOT EXISTS member_continuity_projection (
    singleton BOOLEAN PRIMARY KEY DEFAULT true CHECK (singleton),
    revision BIGINT NOT NULL DEFAULT 0,
    payload JSONB NOT NULL DEFAULT '{}'::jsonb
);

CREATE TABLE IF NOT EXISTS member_handovers (
    id BIGSERIAL PRIMARY KEY,
    member_id TEXT NOT NULL REFERENCES members(id),
    occupancy_id BIGINT REFERENCES incarnations(id),
    source_pid TEXT,
    target_pid TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('replacement', 'reassignment')),
    phase TEXT NOT NULL DEFAULT 'replacing'
        CHECK (phase IN ('replacing', 'reconciling', 'ready')),
    request_key TEXT NOT NULL UNIQUE,
    note TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    ready_at TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS member_handovers_pending
    ON member_handovers(member_id, id) WHERE phase <> 'ready';

CREATE TABLE IF NOT EXISTS member_handover_entries (
    id BIGSERIAL PRIMARY KEY,
    handover_id BIGINT NOT NULL REFERENCES member_handovers(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    resource_key TEXT NOT NULL,
    item_id BIGINT REFERENCES items(id) ON DELETE CASCADE,
    detail JSONB NOT NULL DEFAULT '{}'::jsonb,
    disposition TEXT NOT NULL DEFAULT 'pending'
        CHECK (disposition IN ('pending', 'accepted', 'released', 'superseded')),
    decided_by TEXT,
    decided_at TIMESTAMPTZ,
    reason TEXT,
    UNIQUE(handover_id, kind, resource_key)
);
CREATE INDEX IF NOT EXISTS member_handover_entries_item_pending
    ON member_handover_entries(item_id) WHERE disposition = 'pending';

CREATE TABLE IF NOT EXISTS member_continuity_facts (
    pid TEXT NOT NULL,
    daemon_id TEXT NOT NULL,
    session_uid TEXT NOT NULL,
    occupancy_id BIGINT NOT NULL REFERENCES incarnations(id),
    resources JSONB NOT NULL DEFAULT '{}'::jsonb,
    reported_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (pid, occupancy_id)
);
