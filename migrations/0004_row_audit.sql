-- Teabloom V0.4 migration: append-only row-level change audit log with actor attribution.

CREATE TABLE IF NOT EXISTS teabloom_meta.row_audit_log (
    id             BIGSERIAL PRIMARY KEY,
    table_name     TEXT NOT NULL,
    row_id         BIGINT NOT NULL,
    op             TEXT NOT NULL,
    actor_source   TEXT NOT NULL DEFAULT 'external',
    actor_detail   TEXT,
    batch_id       TEXT,
    row_version    BIGINT,
    before_data    JSONB,
    after_data     JSONB,
    changed_fields JSONB NOT NULL DEFAULT '[]'::jsonb,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_row_audit_table_row
    ON teabloom_meta.row_audit_log (table_name, row_id, id DESC);

CREATE INDEX IF NOT EXISTS idx_row_audit_table_time
    ON teabloom_meta.row_audit_log (table_name, created_at DESC);

CREATE INDEX IF NOT EXISTS idx_row_audit_batch
    ON teabloom_meta.row_audit_log (batch_id)
    WHERE batch_id IS NOT NULL;

CREATE OR REPLACE FUNCTION teabloom_meta.audit_row_change() RETURNS trigger AS $$
DECLARE
    v_actor   TEXT;
    v_detail  TEXT;
    v_batch   TEXT;
    v_op      TEXT;
    v_row_id  BIGINT;
    v_row_ver BIGINT;
    v_before  JSONB;
    v_after   JSONB;
    v_changed JSONB;
BEGIN
    IF current_setting('teabloom.audit_skip', true) = 'on' THEN
        RETURN NULL;
    END IF;

    v_actor  := COALESCE(NULLIF(current_setting('teabloom.actor_source', true), ''), 'external');
    v_detail := NULLIF(current_setting('teabloom.actor_detail', true), '');
    v_batch  := NULLIF(current_setting('teabloom.batch_id', true), '');
    v_op     := COALESCE(NULLIF(current_setting('teabloom.audit_op_override', true), ''), lower(TG_OP));

    IF TG_OP = 'INSERT' THEN
        v_row_id  := NEW.id;
        v_row_ver := NEW.row_version;
        v_before  := NULL;
        v_after   := to_jsonb(NEW) - ARRAY['row_version', 'created_at', 'updated_at'];
        SELECT COALESCE(jsonb_agg(key ORDER BY key), '[]'::jsonb)
        INTO v_changed
        FROM jsonb_each(v_after)
        WHERE key NOT IN ('id', 'sort_order')
          AND value <> 'null'::jsonb;
    ELSIF TG_OP = 'DELETE' THEN
        v_row_id  := OLD.id;
        v_row_ver := OLD.row_version;
        v_before  := to_jsonb(OLD) - ARRAY['row_version', 'created_at', 'updated_at'];
        v_after   := NULL;
        v_changed := '[]'::jsonb;
    ELSE
        v_row_id  := NEW.id;
        v_row_ver := NEW.row_version;
        v_before  := to_jsonb(OLD) - ARRAY['row_version', 'created_at', 'updated_at'];
        v_after   := to_jsonb(NEW) - ARRAY['row_version', 'created_at', 'updated_at'];
        SELECT COALESCE(jsonb_agg(k ORDER BY k), '[]'::jsonb)
        INTO v_changed
        FROM (
            SELECT key AS k FROM jsonb_each(v_before)
            UNION
            SELECT key AS k FROM jsonb_each(v_after)
        ) keys
        WHERE (v_before -> k) IS DISTINCT FROM (v_after -> k);

        IF jsonb_array_length(v_changed) = 0 THEN
            RETURN NULL;
        END IF;
    END IF;

    INSERT INTO teabloom_meta.row_audit_log (
        table_name,
        row_id,
        op,
        actor_source,
        actor_detail,
        batch_id,
        row_version,
        before_data,
        after_data,
        changed_fields
    ) VALUES (
        TG_TABLE_NAME,
        v_row_id,
        v_op,
        v_actor,
        v_detail,
        v_batch,
        v_row_ver,
        v_before,
        v_after,
        v_changed
    );

    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

-- Backfill audit trigger onto all existing user data tables idempotently.
DO $$
DECLARE
    tbl RECORD;
BEGIN
    FOR tbl IN SELECT name FROM teabloom_meta.tables LOOP
        EXECUTE format(
            'DROP TRIGGER IF EXISTS teabloom_row_audit_trg ON teabloom_data.%I',
            tbl.name
        );
        EXECUTE format(
            'CREATE TRIGGER teabloom_row_audit_trg AFTER INSERT OR UPDATE OR DELETE ON teabloom_data.%I FOR EACH ROW EXECUTE FUNCTION teabloom_meta.audit_row_change()',
            tbl.name
        );
    END LOOP;
END $$;
