-- S6 C2: durable main-seat bindings. The API consumer switch defaults off.
-- Binding capture is metadata only; replacements are applied by the API in
-- the occupancy transaction. Data backfill is marker-gated in Python.
SELECT pg_advisory_xact_lock(hashtext('cm_task_changes'));

ALTER TABLE item_holders ADD COLUMN IF NOT EXISTS main_member_id TEXT;
ALTER TABLE item_pushes ADD COLUMN IF NOT EXISTS main_member_id TEXT;
ALTER TABLE item_pushes ADD COLUMN IF NOT EXISTS main_occupancy_id BIGINT REFERENCES incarnations(id);
-- Removing an aged, acknowledged successor removes its superseded delivery
-- chain too; it must never re-enable an obsolete route or block retention.
ALTER TABLE item_pushes ADD COLUMN IF NOT EXISTS superseded_by BIGINT REFERENCES item_pushes(id) ON DELETE CASCADE;
ALTER TABLE boards ADD COLUMN IF NOT EXISTS consumer_bindings JSONB NOT NULL DEFAULT '{}';
ALTER TABLE item_grants ADD COLUMN IF NOT EXISTS grantor_member_id TEXT;
ALTER TABLE board_members ADD COLUMN IF NOT EXISTS main_member_id TEXT;
ALTER TABLE launch_grants ADD COLUMN IF NOT EXISTS main_member_id TEXT;

CREATE INDEX IF NOT EXISTS item_holders_main_member ON item_holders(main_member_id)
    WHERE main_member_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS item_pushes_main_member ON item_pushes(main_member_id)
    WHERE main_member_id IS NOT NULL AND delivered_at IS NULL AND superseded_by IS NULL;

CREATE OR REPLACE FUNCTION consumer_main_member(who TEXT) RETURNS TEXT
LANGUAGE sql STABLE AS $$
    SELECT member_id FROM incarnations
     WHERE pid=who AND role='main' AND ended_at IS NULL
$$;

CREATE OR REPLACE FUNCTION consumer_capture_binding() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_TABLE_NAME = 'item_grants' THEN
        NEW.grantor_member_id := consumer_main_member(NEW.grantor_pid);
    ELSIF TG_TABLE_NAME = 'item_pushes' THEN
        IF NEW.kind <> 'compute_lease' THEN
            NEW.main_member_id := coalesce(NEW.main_member_id, consumer_main_member(NEW.pid));
            IF NEW.main_member_id IS NOT NULL THEN
                NEW.main_occupancy_id := coalesce(NEW.main_occupancy_id,
                    (SELECT id FROM incarnations WHERE pid=NEW.pid AND role='main' AND ended_at IS NULL));
            END IF;
        END IF;
    ELSE
        NEW.main_member_id := coalesce(NEW.main_member_id, consumer_main_member(NEW.pid));
    END IF;
    RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION consumer_capture_board() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE field TEXT; who TEXT; member TEXT; bindings JSONB; captured JSONB;
BEGIN
    IF TG_OP = 'UPDATE' AND NEW.consumer_bindings IS DISTINCT FROM OLD.consumer_bindings THEN
        RETURN NEW; -- trusted replacement transaction supplies the new PID keys
    END IF;
    bindings := NEW.consumer_bindings;
    FOREACH field IN ARRAY ARRAY['orchestrator_pid','steward_pid','gate_editors','waiver_grantors'] LOOP
        IF TG_OP = 'UPDATE' AND to_jsonb(NEW)->field IS NOT DISTINCT FROM to_jsonb(OLD)->field THEN
            CONTINUE;
        END IF;
        captured := '{}'::jsonb;
        FOR who IN SELECT jsonb_array_elements_text(
            CASE WHEN field IN ('gate_editors','waiver_grantors') THEN to_jsonb(NEW)->field
                 ELSE jsonb_build_array(to_jsonb(NEW)->field) END) LOOP
            member := consumer_main_member(who);
            IF member IS NOT NULL THEN
                captured := captured || jsonb_build_object(who,member);
            END IF;
        END LOOP;
        bindings := jsonb_set(bindings, ARRAY[field], captured);
    END LOOP;
    NEW.consumer_bindings := bindings;
    RETURN NEW;
END $$;

DO $$ BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgname='consumer_holder_binding') THEN
        CREATE TRIGGER consumer_holder_binding BEFORE INSERT ON item_holders
            FOR EACH ROW EXECUTE FUNCTION consumer_capture_binding();
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgname='consumer_push_binding') THEN
        CREATE TRIGGER consumer_push_binding BEFORE INSERT ON item_pushes
            FOR EACH ROW EXECUTE FUNCTION consumer_capture_binding();
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgname='consumer_grant_binding') THEN
        CREATE TRIGGER consumer_grant_binding BEFORE INSERT ON item_grants
            FOR EACH ROW EXECUTE FUNCTION consumer_capture_binding();
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgname='consumer_board_binding') THEN
        CREATE TRIGGER consumer_board_binding BEFORE INSERT OR UPDATE OF
            orchestrator_pid,steward_pid,gate_editors,waiver_grantors ON boards
            FOR EACH ROW EXECUTE FUNCTION consumer_capture_board();
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgname='consumer_board_member_binding') THEN
        CREATE TRIGGER consumer_board_member_binding BEFORE INSERT ON board_members
            FOR EACH ROW EXECUTE FUNCTION consumer_capture_binding();
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgname='consumer_launch_binding') THEN
        CREATE TRIGGER consumer_launch_binding BEFORE INSERT ON launch_grants
            FOR EACH ROW EXECUTE FUNCTION consumer_capture_binding();
    END IF;
END $$;
