-- Transactional work queue: reads can test completeness without scanning
-- all historical sources. Source changes and their pending keys commit
-- together, including transactions that allocate a lower event id early.
CREATE SEQUENCE IF NOT EXISTS org_evidence_pending_generation;
CREATE TABLE IF NOT EXISTS org_evidence_pending (
    producer TEXT NOT NULL,
    source_key TEXT NOT NULL,
    source_id BIGINT,
    generation BIGINT NOT NULL DEFAULT nextval('org_evidence_pending_generation'),
    PRIMARY KEY (producer, source_key, generation)
);
CREATE INDEX IF NOT EXISTS org_evidence_pending_order
    ON org_evidence_pending(producer, source_id, generation, source_key);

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
        VALUES (v_producer,v_key,v_seq);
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
WITH marker AS (
    INSERT INTO migrations_applied(name) VALUES ('054_org_evidence_pending')
    ON CONFLICT DO NOTHING RETURNING name
), sources AS (
        SELECT 'items'::text AS producer,s.id::text AS source_key,s.id AS source_id FROM item_events s
        WHERE EXISTS(SELECT 1 FROM marker) AND NOT EXISTS (
            SELECT 1 FROM org_evidence_ingested p WHERE p.producer='items' AND p.source_id=s.id)
        UNION ALL
        SELECT 'receipts',s.id::text,s.id FROM item_receipts s
        WHERE EXISTS(SELECT 1 FROM marker) AND NOT EXISTS (
            SELECT 1 FROM org_evidence_ingested p WHERE p.producer='receipts' AND p.source_id=s.id)
        UNION ALL
        SELECT 'epics',id::text,NULL::bigint FROM groups
        WHERE EXISTS(SELECT 1 FROM marker) AND kind='epic' AND closed_at IS NOT NULL
        UNION ALL
        SELECT 'holds',jsonb_build_array(item_id,pid)::text,NULL::bigint FROM item_holders
        WHERE EXISTS(SELECT 1 FROM marker) AND role IN ('reviewer','approver')
)
INSERT INTO org_evidence_pending(producer,source_key,source_id)
SELECT producer,source_key,source_id FROM sources ON CONFLICT DO NOTHING;

CREATE INDEX IF NOT EXISTS org_evidence_member_order
    ON org_evidence(member_id, occurred_at DESC, source_key DESC);
CREATE INDEX IF NOT EXISTS org_evidence_direct_reverts
    ON org_evidence(corrects) WHERE ref->>'type'='commit_revert';

-- Resolve only the requested commit's descendant reverts. The explicit stack
-- matches current_commits, including unattributed nodes and cyclic inputs,
-- without fetching global commit history or using the SQL recursion stack.
CREATE OR REPLACE FUNCTION org_evidence_commit_current(root TEXT) RETURNS BOOLEAN
LANGUAGE plpgsql STABLE AS $$
DECLARE
    stack TEXT[] := ARRAY[root]; expanded BOOLEAN[] := ARRAY[false];
    visiting TEXT[] := '{}'; resolved JSONB := '{}'; edges JSONB := '{}';
    key TEXT; child TEXT; seen TEXT; children TEXT[]; done BOOLEAN; n INTEGER;
BEGIN
    -- Most authored commits have no revert children. Avoid allocating the
    -- traversal stack/maps for that common indexed lookup.
    IF NOT EXISTS (SELECT 1 FROM org_commit_sources s WHERE s.source_key=root AND s.active) THEN
        RETURN false;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM org_commit_reverts r WHERE r.target_key=root)
       AND NOT EXISTS (SELECT 1 FROM org_evidence e WHERE e.corrects=root
           AND e.ref->>'type'='commit_revert' AND e.ref->>'direct' IS DISTINCT FROM 'false'
           AND EXISTS (SELECT 1 FROM org_commit_scans s WHERE s.repo=e.ref->>'repo'
               AND s.ref=e.ref->>'branch' AND s.head=e.ref->>'head')) THEN
        RETURN true;
    END IF;
    WHILE coalesce(array_length(stack,1),0)>0 LOOP
        n := array_length(stack,1); key := stack[n]; done := expanded[n];
        stack := stack[:n-1]; expanded := expanded[:n-1];
        IF resolved ? key THEN CONTINUE; END IF;
        IF NOT EXISTS (SELECT 1 FROM org_commit_sources s WHERE s.source_key=key AND s.active) THEN
            resolved := resolved || jsonb_build_object(key,false);
        ELSIF done THEN
            resolved := resolved || jsonb_build_object(key,NOT EXISTS (
                SELECT 1 FROM jsonb_array_elements_text(edges->key) c
                WHERE coalesce((resolved->>c.value)::boolean,false)));
            visiting := array_remove(visiting,key);
        ELSIF key=ANY(visiting) THEN
            FOREACH seen IN ARRAY visiting LOOP
                resolved := resolved || jsonb_build_object(seen,false);
            END LOOP;
        ELSE
            visiting := array_append(visiting,key);
            SELECT coalesce(array_agg(e.child),'{}'::text[]) INTO children FROM (
                SELECT r.source_key AS child FROM org_commit_reverts r WHERE r.target_key=key
                UNION
                SELECT e.ref->>'source_key' FROM org_evidence e
                WHERE e.corrects=key AND e.ref->>'type'='commit_revert'
                  AND e.ref->>'direct' IS DISTINCT FROM 'false'
                  AND EXISTS (SELECT 1 FROM org_commit_scans s WHERE s.repo=e.ref->>'repo'
                      AND s.ref=e.ref->>'branch' AND s.head=e.ref->>'head')
            ) e WHERE e.child IS NOT NULL;
            edges := edges || jsonb_build_object(key,to_jsonb(children));
            stack := array_append(stack,key); expanded := array_append(expanded,true);
            FOREACH child IN ARRAY children LOOP
                IF NOT resolved ? child THEN
                    stack := array_append(stack,child); expanded := array_append(expanded,false);
                END IF;
            END LOOP;
        END IF;
    END LOOP;
    RETURN coalesce((resolved->>root)::boolean,false);
END $$;
