-- Schedule snapshots and notifications commit atomically with lease changes.
ALTER TABLE compute_leases ADD COLUMN IF NOT EXISTS holder_name text;

CREATE TABLE IF NOT EXISTS compute_schedule_outbox (
    seq bigserial PRIMARY KEY,
    event_id text NOT NULL UNIQUE,
    event_time timestamptz NOT NULL,
    schedule jsonb NOT NULL,
    delivered_at timestamptz
);
CREATE INDEX IF NOT EXISTS compute_schedule_outbox_pending
    ON compute_schedule_outbox(seq) WHERE delivered_at IS NULL;

CREATE OR REPLACE FUNCTION compute_schedule_snapshot(observed timestamptz)
RETURNS jsonb LANGUAGE sql AS $$
    WITH recent AS (
        SELECT id FROM compute_leases WHERE status IN ('released','failed')
        ORDER BY released_at DESC NULLS LAST, created_at DESC, id LIMIT 50
    ), bookings AS (
        SELECT l.*, coalesce(nullif(l.holder_name,''),
            (SELECT m.handle FROM incarnations i JOIN members m ON m.id=i.member_id
             WHERE i.pid=l.owner ORDER BY i.started_at DESC LIMIT 1), l.owner) AS holder_label,
            CASE priority WHEN 'v221-gate' THEN 0 WHEN 'normal' THEN 1 ELSE 2 END AS rank
        FROM compute_leases l WHERE status IN ('queued','granting','active','releasing')
            OR id IN (SELECT id FROM recent)
    )
    SELECT jsonb_build_object('observed_at', observed, 'available', true,
        'coverage', 'CM lease authority: all holders, current/queued and latest 50 recent; excludes legacy lq, manual and external bookings',
        'bookings', coalesce(jsonb_agg(jsonb_build_object(
            'id', id::text, 'box', coalesce(box,''),
            'slot', coalesce(array_to_string(slot_ids, ';'), ''),
            'holder', holder_label, 'holder_id', owner,
            'status', status, 'purpose', purpose, 'starts_at', granted_at,
            'ends_at', CASE WHEN status IN ('released','failed') THEN released_at ELSE expires_at END,
            'created_at', created_at, 'cpus', cpus, 'mem_gb', mem_gb::text
        ) ORDER BY rank, created_at, id), '[]'::jsonb)) FROM bookings
$$;

CREATE OR REPLACE FUNCTION compute_schedule_lock()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    -- Same lock as the planning authority; serialize snapshot/commit order.
    PERFORM pg_advisory_xact_lock(746392015);
    RETURN NULL;
END $$;

CREATE OR REPLACE FUNCTION compute_schedule_emit()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    stamp timestamptz := clock_timestamp();
    sequence bigint;
BEGIN
    INSERT INTO compute_schedule_outbox(event_id,event_time,schedule)
        VALUES ('cm-lease:' || gen_random_uuid()::text, stamp, compute_schedule_snapshot(stamp))
        RETURNING seq INTO sequence;
    PERFORM pg_notify('cm_compute_schedule', sequence::text);
    RETURN NULL;
END $$;

DROP TRIGGER IF EXISTS compute_schedule_lease_lock ON compute_leases;
CREATE TRIGGER compute_schedule_lease_lock BEFORE INSERT OR UPDATE OR DELETE ON compute_leases
    FOR EACH STATEMENT EXECUTE FUNCTION compute_schedule_lock();
DROP TRIGGER IF EXISTS compute_schedule_lease_insert ON compute_leases;
CREATE TRIGGER compute_schedule_lease_insert AFTER INSERT OR DELETE ON compute_leases
    FOR EACH ROW EXECUTE FUNCTION compute_schedule_emit();
DROP TRIGGER IF EXISTS compute_schedule_lease_update ON compute_leases;
CREATE TRIGGER compute_schedule_lease_update AFTER UPDATE ON compute_leases
    FOR EACH ROW WHEN (
        (OLD.status,OLD.box,OLD.slot_ids,OLD.holder_name,OLD.purpose,OLD.granted_at,OLD.expires_at,OLD.released_at,OLD.cpus,OLD.mem_gb)
        IS DISTINCT FROM
        (NEW.status,NEW.box,NEW.slot_ids,NEW.holder_name,NEW.purpose,NEW.granted_at,NEW.expires_at,NEW.released_at,NEW.cpus,NEW.mem_gb)
    ) EXECUTE FUNCTION compute_schedule_emit();
DROP TRIGGER IF EXISTS compute_schedule_box_lock ON compute_boxes;
CREATE TRIGGER compute_schedule_box_lock BEFORE INSERT OR UPDATE OR DELETE ON compute_boxes
    FOR EACH STATEMENT EXECUTE FUNCTION compute_schedule_lock();
DROP TRIGGER IF EXISTS compute_schedule_box_change ON compute_boxes;
CREATE TRIGGER compute_schedule_box_change AFTER INSERT OR UPDATE OR DELETE ON compute_boxes
    FOR EACH STATEMENT EXECUTE FUNCTION compute_schedule_emit();

-- Idempotent startup seed, including an empty authority.
SELECT pg_advisory_xact_lock(746392015);
INSERT INTO compute_schedule_outbox(event_id,event_time,schedule)
    SELECT 'cm-lease:' || gen_random_uuid()::text, now(), compute_schedule_snapshot(now())
    WHERE NOT EXISTS (SELECT 1 FROM compute_schedule_outbox);
