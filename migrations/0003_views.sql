-- Teabloom V0.3 migration: multi-view ordering, uniqueness, timestamps, and live view change notifications.

ALTER TABLE teabloom_meta.views
    ADD COLUMN IF NOT EXISTS position INT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS updated_at TIMESTAMPTZ NOT NULL DEFAULT now();

CREATE UNIQUE INDEX IF NOT EXISTS idx_teabloom_views_table_name
    ON teabloom_meta.views (table_id, name);

CREATE OR REPLACE FUNCTION teabloom_meta.notify_views_change() RETURNS trigger AS $$
DECLARE
    tbl_id   BIGINT;
    tbl_name TEXT;
    v_id     BIGINT;
    payload  JSONB;
BEGIN
    IF TG_OP = 'DELETE' THEN
        tbl_id := OLD.table_id;
        v_id   := OLD.id;
    ELSE
        tbl_id := NEW.table_id;
        v_id   := NEW.id;
    END IF;

    SELECT name INTO tbl_name FROM teabloom_meta.tables WHERE id = tbl_id;
    IF tbl_name IS NOT NULL THEN
        payload := jsonb_build_object(
            'table', tbl_name,
            'op',    'V',
            'id',    v_id,
            'ver',   1
        );
        PERFORM pg_notify('teabloom_changes', payload::text);
    END IF;
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS teabloom_views_notify_trg ON teabloom_meta.views;
CREATE TRIGGER teabloom_views_notify_trg
    AFTER INSERT OR UPDATE OR DELETE ON teabloom_meta.views
    FOR EACH ROW EXECUTE FUNCTION teabloom_meta.notify_views_change();
