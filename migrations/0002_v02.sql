-- Teabloom V0.2 migration: schema change notifications and unique page layout names.

CREATE UNIQUE INDEX IF NOT EXISTS idx_teabloom_pages_name
    ON teabloom_meta.pages (name);

-- Notify open clients whenever formula or column metadata changes (e.g. via MCP upsert_formula_column).
CREATE OR REPLACE FUNCTION teabloom_meta.notify_schema_change() RETURNS trigger AS $$
DECLARE
    tbl_id   BIGINT;
    tbl_name TEXT;
    col_id   BIGINT;
    col_ver  BIGINT;
    payload  JSONB;
BEGIN
    IF TG_OP = 'DELETE' THEN
        tbl_id  := OLD.table_id;
        col_id  := OLD.id;
        col_ver := COALESCE(OLD.formula_version, 1);
    ELSE
        tbl_id  := NEW.table_id;
        col_id  := NEW.id;
        col_ver := COALESCE(NEW.formula_version, 1);
    END IF;

    SELECT name INTO tbl_name FROM teabloom_meta.tables WHERE id = tbl_id;
    IF tbl_name IS NOT NULL THEN
        payload := jsonb_build_object(
            'table', tbl_name,
            'op',    'S',
            'id',    col_id,
            'ver',   col_ver
        );
        PERFORM pg_notify('teabloom_changes', payload::text);
    END IF;
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS teabloom_columns_notify_trg ON teabloom_meta.columns;
CREATE TRIGGER teabloom_columns_notify_trg
    AFTER INSERT OR UPDATE OR DELETE ON teabloom_meta.columns
    FOR EACH ROW EXECUTE FUNCTION teabloom_meta.notify_schema_change();

CREATE OR REPLACE FUNCTION teabloom_meta.notify_tables_change() RETURNS trigger AS $$
DECLARE
    tbl_name TEXT;
    tbl_id   BIGINT;
    payload  JSONB;
BEGIN
    IF TG_OP = 'DELETE' THEN
        tbl_name := OLD.name;
        tbl_id   := OLD.id;
    ELSE
        tbl_name := NEW.name;
        tbl_id   := NEW.id;
    END IF;

    payload := jsonb_build_object(
        'table', tbl_name,
        'op',    'T',
        'id',    tbl_id,
        'ver',   1
    );
    PERFORM pg_notify('teabloom_changes', payload::text);
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS teabloom_tables_notify_trg ON teabloom_meta.tables;
CREATE TRIGGER teabloom_tables_notify_trg
    AFTER INSERT OR UPDATE OR DELETE ON teabloom_meta.tables
    FOR EACH ROW EXECUTE FUNCTION teabloom_meta.notify_tables_change();
