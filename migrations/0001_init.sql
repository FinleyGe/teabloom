-- Teabloom V0.1 initial schema: metadata tables, data schema, and lightweight LISTEN/NOTIFY trigger.

CREATE SCHEMA IF NOT EXISTS teabloom_meta;
CREATE SCHEMA IF NOT EXISTS teabloom_data;

-- 1. Logical table registry
CREATE TABLE IF NOT EXISTS teabloom_meta.tables (
    id              BIGSERIAL PRIMARY KEY,
    name            TEXT NOT NULL UNIQUE,
    display_name    TEXT NOT NULL,
    tree_enabled    BOOLEAN NOT NULL DEFAULT FALSE,
    primary_col_id  BIGINT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- 2. Column definitions & formula metadata
CREATE TABLE IF NOT EXISTS teabloom_meta.columns (
    id              BIGSERIAL PRIMARY KEY,
    table_id        BIGINT NOT NULL REFERENCES teabloom_meta.tables(id) ON DELETE CASCADE,
    name            TEXT NOT NULL,
    display_name    TEXT NOT NULL,
    col_type        TEXT NOT NULL,
    is_formula      BOOLEAN NOT NULL DEFAULT FALSE,
    formula_expr    TEXT,
    formula_version INT NOT NULL DEFAULT 1,
    options_json    JSONB NOT NULL DEFAULT '{}'::jsonb,
    width_px        REAL NOT NULL DEFAULT 160,
    position        INT NOT NULL,
    UNIQUE (table_id, name)
);

-- 3. View configurations
CREATE TABLE IF NOT EXISTS teabloom_meta.views (
    id              BIGSERIAL PRIMARY KEY,
    table_id        BIGINT NOT NULL REFERENCES teabloom_meta.tables(id) ON DELETE CASCADE,
    name            TEXT NOT NULL,
    view_type       TEXT NOT NULL,
    config_json     JSONB NOT NULL DEFAULT '{}'::jsonb
);

-- 4. Workspace pages & DockArea layout persistence
CREATE TABLE IF NOT EXISTS teabloom_meta.pages (
    id              BIGSERIAL PRIMARY KEY,
    name            TEXT NOT NULL,
    dock_state_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- 5. Multi-widget linkage rules
CREATE TABLE IF NOT EXISTS teabloom_meta.widget_links (
    id                  BIGSERIAL PRIMARY KEY,
    page_id             BIGINT NOT NULL REFERENCES teabloom_meta.pages(id) ON DELETE CASCADE,
    source_widget_id    TEXT NOT NULL,
    target_widget_id    TEXT NOT NULL,
    link_kind           TEXT NOT NULL,
    target_column_name  TEXT
);

-- Generic lightweight change notification trigger (well under PG's 8,000-byte NOTIFY limit)
CREATE OR REPLACE FUNCTION teabloom_meta.notify_row_change() RETURNS trigger AS $$
DECLARE
    payload JSONB;
    rec_id  BIGINT;
    rec_ver BIGINT;
BEGIN
    IF TG_OP = 'DELETE' THEN
        rec_id  := OLD.id;
        rec_ver := OLD.row_version;
    ELSE
        rec_id  := NEW.id;
        rec_ver := NEW.row_version;
    END IF;

    payload := jsonb_build_object(
        'table', TG_TABLE_NAME,
        'op',    left(TG_OP, 1),
        'id',    rec_id,
        'ver',   rec_ver
    );
    PERFORM pg_notify('teabloom_changes', payload::text);
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;
