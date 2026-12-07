-- Transactional work queue: reads can test completeness without scanning
-- all historical sources. Source changes and their pending keys commit
-- together, including transactions that allocate a lower event id early.
CREATE TABLE IF NOT EXISTS org_evidence_pending (
    producer TEXT NOT NULL,
    source_key TEXT NOT NULL,
    source_id BIGINT,
    generation BIGINT NOT NULL DEFAULT 1,
    PRIMARY KEY (producer, source_key)
);
CREATE INDEX IF NOT EXISTS org_evidence_pending_order
    ON org_evidence_pending(producer, source_id, source_key);
CREATE TABLE IF NOT EXISTS org_evidence_pending_initialized (
    singleton BOOLEAN PRIMARY KEY DEFAULT true CHECK (singleton)
);

CREATE OR REPLACE FUNCTION org_evidence_queue_source() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE v_producer TEXT := TG_ARGV[0]; v_key TEXT; v_seq BIGINT; eligible BOOLEAN := true;
BEGIN
    IF v_producer IN ('items','receipts') THEN
        IF TG_OP='DELETE' THEN v_key := OLD.id::text;
        ELSE v_key := NEW.id::text; v_seq := NEW.id; END IF;
    ELSIF v_producer='epics' THEN
        IF TG_OP='DELETE' THEN v_key := OLD.id::text;
        ELSE v_key := NEW.id::text; eligible := NEW.kind='epic' AND NEW.closed_at IS NOT NULL; END IF;
    ELSE
        IF TG_OP='DELETE' THEN v_key := jsonb_build_array(OLD.item_id,OLD.pid)::text;
        ELSE v_key := jsonb_build_array(NEW.item_id,NEW.pid)::text;
             eligible := NEW.role IN ('reviewer','approver'); END IF;
    END IF;
    IF TG_OP='DELETE' OR NOT coalesce(eligible,false) THEN
        DELETE FROM org_evidence_pending p WHERE p.producer=v_producer AND p.source_key=v_key;
    ELSE
        INSERT INTO org_evidence_pending(producer,source_key,source_id)
        VALUES (v_producer,v_key,v_seq)
        ON CONFLICT (producer,source_key) DO UPDATE
            SET generation=org_evidence_pending.generation+1;
    END IF;
    RETURN NULL;
END $$;

CREATE OR REPLACE FUNCTION org_evidence_queue_ack() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM org_evidence_pending
    WHERE producer=NEW.producer AND source_key=NEW.source_id::text;
    RETURN NULL;
END $$;

CREATE OR REPLACE TRIGGER org_evidence_queue_items AFTER INSERT OR DELETE ON item_events
    FOR EACH ROW EXECUTE FUNCTION org_evidence_queue_source('items');
CREATE OR REPLACE TRIGGER org_evidence_queue_receipts AFTER INSERT OR DELETE ON item_receipts
    FOR EACH ROW EXECUTE FUNCTION org_evidence_queue_source('receipts');
CREATE OR REPLACE TRIGGER org_evidence_queue_epics AFTER INSERT OR UPDATE OR DELETE ON groups
    FOR EACH ROW EXECUTE FUNCTION org_evidence_queue_source('epics');
CREATE OR REPLACE TRIGGER org_evidence_queue_holds AFTER INSERT OR UPDATE OR DELETE ON item_holders
    FOR EACH ROW EXECUTE FUNCTION org_evidence_queue_source('holds');
CREATE OR REPLACE TRIGGER org_evidence_queue_ack AFTER INSERT ON org_evidence_ingested
    FOR EACH ROW EXECUTE FUNCTION org_evidence_queue_ack();

-- The trigger DDL's source-table locks make this one-time bootstrap atomic
-- with its cutover. No source rows are changed. Reruns do not rescan history.
DO $$ BEGIN
    IF NOT EXISTS (SELECT 1 FROM org_evidence_pending_initialized) THEN
        INSERT INTO org_evidence_pending(producer,source_key,source_id)
        SELECT 'items',s.id::text,s.id FROM item_events s WHERE NOT EXISTS (
            SELECT 1 FROM org_evidence_ingested p WHERE p.producer='items' AND p.source_id=s.id)
        ON CONFLICT DO NOTHING;
        INSERT INTO org_evidence_pending(producer,source_key,source_id)
        SELECT 'receipts',s.id::text,s.id FROM item_receipts s WHERE NOT EXISTS (
            SELECT 1 FROM org_evidence_ingested p WHERE p.producer='receipts' AND p.source_id=s.id)
        ON CONFLICT DO NOTHING;
        INSERT INTO org_evidence_pending(producer,source_key)
        SELECT 'epics',id::text FROM groups WHERE kind='epic' AND closed_at IS NOT NULL
        ON CONFLICT DO NOTHING;
        INSERT INTO org_evidence_pending(producer,source_key)
        SELECT 'holds',jsonb_build_array(item_id,pid)::text FROM item_holders
        WHERE role IN ('reviewer','approver') ON CONFLICT DO NOTHING;
        INSERT INTO org_evidence_pending_initialized VALUES (true) ON CONFLICT DO NOTHING;
    END IF;
END $$;

CREATE INDEX IF NOT EXISTS org_evidence_member_order
    ON org_evidence(member_id, occurred_at DESC, source_key DESC);
CREATE INDEX IF NOT EXISTS org_evidence_direct_reverts
    ON org_evidence(corrects) WHERE ref->>'type'='commit_revert';
