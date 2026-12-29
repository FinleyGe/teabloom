use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous,
};
use sqlx::{Executor, Row, Sqlite, SqliteConnection, SqlitePool, Transaction};

use crate::config::TeabloomConfig;
use crate::error::{CoreError, Result};
use crate::ident::{
    validate_column_name, validate_column_name_for_type, validate_ident, validate_table_name,
};
use crate::import_export::{
    ImportCommitPlan, ImportCommitResult, MAX_IMPORT_ROWS, MAX_PASTE_ROWS, PasteCommitPlan,
    PasteCommitResult, PasteUndoRedoResult,
};
use crate::memory_store::{
    coerce_cell_for_column, extract_audit_row_values, parse_json_values_strict, prefix_batch_err,
    resolve_batch_target_id, row_to_audit_map,
};
use crate::model::{
    ActorSource, AuditContext, BatchOpResult, BatchRowOp, BatchWriteResult, CellValue,
    ChildDeletePolicy, ColId, ColType, ColumnOptions, ColumnSchema, ColumnUpdatePatch,
    resolve_updated_column_options, validate_column_options,
    NewColumnDef, NewTableDef, PageLayout, RollbackResult, RowAuditEntry, RowData, RowId,
    TableSchema, TableSummary, ViewConfig, ViewDef, ViewType, WidgetLink, WidgetLinkKind,
};
use crate::pg::validate_batch_ops_structure;
use crate::seed::{
    SeedRowSpec, build_stress_test_snapshot, inventory_table_def, sample_inventory_rows,
    sample_suppliers_rows, sample_todos_rows, stress_inventory_table_def, suppliers_table_def,
    todos_table_def,
};
use crate::store::{ChangeSubscriber, StoreKind, WorkspaceStore};
use crate::tree::{SORT_ORDER_STEP, TableSnapshot};

static SQLITE_BATCH_SEQ: AtomicU64 = AtomicU64::new(1);

const SQLITE_SCHEMA_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS _tb_tables (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL UNIQUE,
    display_name TEXT NOT NULL,
    tree_enabled INTEGER NOT NULL DEFAULT 1,
    primary_col_id INTEGER,
    next_row_id INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS _tb_columns (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    table_id INTEGER NOT NULL REFERENCES _tb_tables(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    display_name TEXT NOT NULL,
    col_type TEXT NOT NULL,
    is_formula INTEGER NOT NULL DEFAULT 0,
    formula_expr TEXT,
    formula_version INTEGER NOT NULL DEFAULT 1,
    options_json TEXT NOT NULL DEFAULT '{}',
    width_px REAL NOT NULL DEFAULT 150.0,
    position INTEGER NOT NULL DEFAULT 0,
    UNIQUE (table_id, name)
);
CREATE INDEX IF NOT EXISTS idx_tb_columns_table_pos ON _tb_columns (table_id, position, id);

CREATE TABLE IF NOT EXISTS _tb_rows (
    table_id INTEGER NOT NULL REFERENCES _tb_tables(id) ON DELETE CASCADE,
    id INTEGER NOT NULL,
    parent_id INTEGER,
    sort_order REAL NOT NULL DEFAULT 0.0,
    row_version INTEGER NOT NULL DEFAULT 1,
    values_json TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (table_id, id)
);
CREATE INDEX IF NOT EXISTS idx_tb_rows_table_parent_sort
    ON _tb_rows (table_id, parent_id, sort_order, id);

CREATE TABLE IF NOT EXISTS _tb_views (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    table_id INTEGER NOT NULL REFERENCES _tb_tables(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    view_type TEXT NOT NULL DEFAULT 'tree_grid',
    config_json TEXT NOT NULL DEFAULT '{}',
    position INTEGER NOT NULL DEFAULT 0,
    UNIQUE (table_id, name)
);
CREATE INDEX IF NOT EXISTS idx_tb_views_table_pos ON _tb_views (table_id, position, id);

CREATE TABLE IF NOT EXISTS _tb_pages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL UNIQUE,
    dock_state_json TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS _tb_widget_links (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    page_id INTEGER NOT NULL REFERENCES _tb_pages(id) ON DELETE CASCADE,
    source_widget_id TEXT NOT NULL,
    target_widget_id TEXT NOT NULL,
    link_kind TEXT NOT NULL,
    target_column_name TEXT
);
CREATE INDEX IF NOT EXISTS idx_tb_widget_links_page ON _tb_widget_links (page_id, id);

CREATE TABLE IF NOT EXISTS _tb_row_audit_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    table_name TEXT NOT NULL,
    row_id INTEGER NOT NULL,
    op TEXT NOT NULL,
    actor_source TEXT NOT NULL,
    actor_detail TEXT,
    batch_id TEXT,
    row_version INTEGER,
    before_data_json TEXT,
    after_data_json TEXT,
    changed_fields_json TEXT NOT NULL DEFAULT '[]',
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_tb_audit_table_row
    ON _tb_row_audit_log (table_name, row_id, id DESC);
CREATE INDEX IF NOT EXISTS idx_tb_audit_table_id
    ON _tb_row_audit_log (table_name, id DESC);
"#;

/// Local single-file SQLite implementation of [`WorkspaceStore`].
///
/// Uses bundled `libsqlite3` via `sqlx`'s `sqlite` feature with `WAL`, `synchronous = NORMAL`,
/// `foreign_keys = ON`, and `busy_timeout = 5000` so Desktop and `teabloom-mcp` can safely share
/// the same `.db` file without an external database server.
#[derive(Clone)]
pub struct SqliteStore {
    pool: SqlitePool,
    connection_uri: String,
    default_audit: AuditContext,
}

impl SqliteStore {
    /// Open (or create) a SQLite workspace database at `sqlite://<path>` or `sqlite::memory:`,
    /// apply concurrency/durability pragmas, and initialize internal tables idempotently.
    pub async fn connect(database_url: &str) -> Result<Self> {
        let resolved_path = TeabloomConfig::resolve_sqlite_path(database_url)?;

        let (pool, connection_uri) = match resolved_path {
            Some(path) => {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    ensure_private_dir(parent)?;
                }
                let opts = SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(true)
                    .journal_mode(SqliteJournalMode::Wal)
                    .synchronous(SqliteSynchronous::Normal)
                    .foreign_keys(true)
                    .busy_timeout(Duration::from_millis(5000));

                let pool = SqlitePoolOptions::new()
                    .max_connections(5)
                    .acquire_timeout(Duration::from_secs(10))
                    .connect_with(opts)
                    .await?;

                tighten_file_permissions(&path);
                let uri = TeabloomConfig::sqlite_url_for_path(&path);
                (pool, uri)
            }
            None => {
                let opts = SqliteConnectOptions::from_str("sqlite::memory:")?
                    .foreign_keys(true)
                    .busy_timeout(Duration::from_millis(5000));

                // In-memory SQLite databases are per-connection; keep pool size at 1 so all
                // operations share the same database.
                let pool = SqlitePoolOptions::new()
                    .max_connections(1)
                    .acquire_timeout(Duration::from_secs(10))
                    .connect_with(opts)
                    .await?;

                (pool, "sqlite::memory:".to_string())
            }
        };

        let store = Self {
            pool,
            connection_uri,
            default_audit: AuditContext::default(),
        };
        store.init_schema().await?;
        Ok(store)
    }

    pub fn with_audit_context(mut self, ctx: AuditContext) -> Self {
        self.default_audit = ctx;
        self
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Idempotently create internal metadata, row, view, page, widget-link, and audit tables.
    pub async fn init_schema(&self) -> Result<()> {
        let mut tx = self.begin_immediate().await?;
        tx.execute(SQLITE_SCHEMA_DDL).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn begin_immediate(&self) -> Result<Transaction<'_, Sqlite>> {
        Ok(self.pool.begin_with("BEGIN IMMEDIATE").await?)
    }

    fn alloc_batch_id(override_id: Option<&str>) -> String {
        if let Some(existing) = override_id
            && !existing.trim().is_empty()
        {
            return existing.trim().to_string();
        }
        let seq = SQLITE_BATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        format!(
            "sqlite-batch-{}-{}-{seq:06}",
            std::process::id(),
            Utc::now().timestamp_millis()
        )
    }
}

impl ChangeSubscriber for SqliteStore {}

#[async_trait]
impl WorkspaceStore for SqliteStore {
    fn kind(&self) -> StoreKind {
        StoreKind::Sqlite
    }

    fn connection_uri(&self) -> Option<&str> {
        Some(&self.connection_uri)
    }

    fn audit_context(&self) -> &AuditContext {
        &self.default_audit
    }

    // -----------------------------------------------------------------------
    // Table & Column DDL
    // -----------------------------------------------------------------------

    async fn create_table(&self, def: &NewTableDef) -> Result<TableSchema> {
        let mut tx = self.begin_immediate().await?;
        let schema = create_table_tx(&mut tx, def).await?;
        tx.commit().await?;
        Ok(schema)
    }

    async fn list_tables(&self) -> Result<Vec<TableSummary>> {
        let rows = sqlx::query(
            r#"
            SELECT
                t.id,
                t.name,
                t.display_name,
                t.tree_enabled,
                t.primary_col_id,
                COUNT(r.id) AS row_count
            FROM _tb_tables t
            LEFT JOIN _tb_rows r ON r.table_id = t.id
            GROUP BY t.id
            ORDER BY t.id ASC
            "#,
        )
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|r| TableSummary {
                id: r.get("id"),
                name: r.get("name"),
                display_name: r.get("display_name"),
                tree_enabled: r.get::<i64, _>("tree_enabled") != 0,
                primary_col_id: r.get("primary_col_id"),
                row_count: r.get("row_count"),
            })
            .collect())
    }

    async fn load_table_schema(&self, table_name: &str) -> Result<TableSchema> {
        validate_table_name(table_name)?;
        let mut conn = self.pool.acquire().await?;
        load_table_schema_conn(&mut conn, table_name).await
    }

    async fn load_table_snapshot(&self, table_name: &str) -> Result<TableSnapshot> {
        validate_table_name(table_name)?;
        let mut conn = self.pool.acquire().await?;
        let schema = load_table_schema_conn(&mut conn, table_name).await?;
        let rows = load_all_rows_conn(&mut conn, &schema).await?;
        Ok(TableSnapshot::new(schema, rows))
    }

    async fn add_column(&self, table_name: &str, def: &NewColumnDef) -> Result<ColumnSchema> {
        validate_table_name(table_name)?;
        validate_column_name_for_type(&def.name, def.col_type)?;
        let mut tx = self.begin_immediate().await?;
        let schema = load_table_schema_conn(&mut tx, table_name).await?;
        if schema.columns.iter().any(|c| c.name == def.name) {
            return Err(CoreError::ConstraintViolation(format!(
                "column `{}` already exists in table `{table_name}`",
                def.name
            )));
        }
        let next_pos = schema
            .columns
            .iter()
            .map(|c| c.position)
            .max()
            .unwrap_or(-1)
            + 1;
        let is_formula = def.is_formula || def.col_type == ColType::Formula;
        let col_type = if is_formula {
            ColType::Formula
        } else {
            def.col_type
        };
        validate_column_options(&def.name, col_type, &def.options)?;
        let width_px = if def.width_px > 0.0 {
            def.width_px
        } else {
            150.0
        };
        let options_json = serde_json::to_string(&def.options)?;

        let res = sqlx::query(
            r#"
            INSERT INTO _tb_columns
                (table_id, name, display_name, col_type, is_formula, formula_expr, formula_version, options_json, width_px, position)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8, ?9)
            "#,
        )
        .bind(schema.id)
        .bind(&def.name)
        .bind(&def.display_name)
        .bind(col_type.as_str())
        .bind(if is_formula { 1i64 } else { 0i64 })
        .bind(&def.formula_expr)
        .bind(&options_json)
        .bind(width_px as f64)
        .bind(next_pos)
        .execute(&mut *tx)
        .await?;

        let col_id = res.last_insert_rowid();
        tx.commit().await?;

        Ok(ColumnSchema {
            id: col_id,
            table_id: schema.id,
            name: def.name.clone(),
            display_name: def.display_name.clone(),
            col_type,
            is_formula,
            formula_expr: def.formula_expr.clone(),
            formula_version: 1,
            options: def.options.clone(),
            width_px,
            position: next_pos,
        })
    }

    async fn update_column(
        &self,
        table_name: &str,
        col_name: &str,
        patch: &ColumnUpdatePatch,
    ) -> Result<ColumnSchema> {
        validate_table_name(table_name)?;
        validate_ident(col_name)?;
        let mut tx = self.begin_immediate().await?;
        let schema = load_table_schema_conn(&mut tx, table_name).await?;
        let existing = schema
            .column_by_name(col_name)
            .ok_or_else(|| CoreError::UnknownColumn {
                table: table_name.to_string(),
                column: col_name.to_string(),
            })?
            .clone();

        let next_display = match &patch.display_name {
            Some(dn) => {
                let t = dn.trim();
                if t.is_empty() {
                    return Err(CoreError::InvalidValue {
                        column: "display_name".to_string(),
                        expected: "non-empty string".to_string(),
                        detail: "column display name cannot be empty".to_string(),
                    });
                }
                t.to_string()
            }
            None => existing.display_name.clone(),
        };

        let next_type = patch.col_type.unwrap_or(existing.col_type);
        let next_options = resolve_updated_column_options(
            col_name,
            &existing.options,
            next_type,
            patch.options.as_ref(),
        )?;
        let next_width = patch
            .width_px
            .map(|w| w.clamp(60.0, 1200.0))
            .unwrap_or(existing.width_px);

        if next_type != existing.col_type {
            if existing.is_formula || existing.col_type.is_virtual() || next_type.is_virtual() {
                return Err(CoreError::ConstraintViolation(
                    "cannot convert between physical, formula, and system timestamp column types"
                        .to_string(),
                ));
            }
            if existing.col_type == ColType::Attachment && next_type != ColType::Text {
                return Err(CoreError::ConstraintViolation(
                    "attachment columns can only be converted to text (filename list)".to_string(),
                ));
            }
            if existing.col_type != ColType::Attachment && next_type == ColType::Attachment {
                return Err(CoreError::ConstraintViolation(
                    "cannot convert an existing column into an attachment column".to_string(),
                ));
            }
            let lossless_text_swap = matches!(
                (existing.col_type, next_type),
                (ColType::Text, ColType::Url) | (ColType::Url, ColType::Text)
            );
            if !lossless_text_swap {
                let rows = load_all_rows_conn(&mut tx, &schema).await?;
                for mut row in rows {
                    if let Some(val) = row.values.get(col_name) {
                        let raw = val.display_string();
                        let converted =
                            CellValue::parse_from_input(col_name, next_type, &raw, &next_options)
                                .unwrap_or(CellValue::Null);
                        row.values.insert(col_name.to_string(), converted);
                        let values_json = serialize_row_values(&schema, &row.values)?;
                        sqlx::query(
                            "UPDATE _tb_rows SET values_json = ?1 WHERE table_id = ?2 AND id = ?3",
                        )
                        .bind(&values_json)
                        .bind(schema.id)
                        .bind(row.id)
                        .execute(&mut *tx)
                        .await?;
                    }
                }
            }
        }

        let options_json = serde_json::to_string(&next_options)?;
        sqlx::query(
            r#"
            UPDATE _tb_columns
            SET display_name = ?1, col_type = ?2, options_json = ?3, width_px = ?4
            WHERE id = ?5
            "#,
        )
        .bind(&next_display)
        .bind(next_type.as_str())
        .bind(&options_json)
        .bind(next_width as f64)
        .bind(existing.id)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;

        Ok(ColumnSchema {
            display_name: next_display,
            col_type: next_type,
            options: next_options,
            width_px: next_width,
            ..existing
        })
    }

    async fn drop_column(&self, table_name: &str, col_name: &str) -> Result<()> {
        validate_table_name(table_name)?;
        validate_ident(col_name)?;
        let mut tx = self.begin_immediate().await?;
        let schema = load_table_schema_conn(&mut tx, table_name).await?;
        let removed = schema
            .column_by_name(col_name)
            .ok_or_else(|| CoreError::UnknownColumn {
                table: table_name.to_string(),
                column: col_name.to_string(),
            })?
            .clone();

        if schema.columns.len() <= 1 {
            return Err(CoreError::ConstraintViolation(format!(
                "cannot drop the last remaining column `{col_name}` in table `{table_name}`"
            )));
        }

        sqlx::query("DELETE FROM _tb_columns WHERE id = ?1")
            .bind(removed.id)
            .execute(&mut *tx)
            .await?;

        // Strip removed column key from stored JSON payloads.
        let raw_rows = sqlx::query("SELECT id, values_json FROM _tb_rows WHERE table_id = ?1")
            .bind(schema.id)
            .fetch_all(&mut *tx)
            .await?;
        for r in raw_rows {
            let rid: RowId = r.get("id");
            let vjson: String = r.get("values_json");
            let mut map: serde_json::Map<String, serde_json::Value> =
                serde_json::from_str(&vjson).unwrap_or_default();
            if map.remove(col_name).is_some() {
                let updated_json = serde_json::to_string(&map)?;
                sqlx::query("UPDATE _tb_rows SET values_json = ?1 WHERE table_id = ?2 AND id = ?3")
                    .bind(&updated_json)
                    .bind(schema.id)
                    .bind(rid)
                    .execute(&mut *tx)
                    .await?;
            }
        }

        if schema.primary_col_id == Some(removed.id) {
            let remaining: Vec<&ColumnSchema> = schema
                .columns
                .iter()
                .filter(|c| c.id != removed.id)
                .collect();
            let next_primary = remaining
                .iter()
                .find(|c| !c.is_virtual())
                .or_else(|| remaining.first())
                .map(|c| c.id);
            sqlx::query("UPDATE _tb_tables SET primary_col_id = ?1 WHERE id = ?2")
                .bind(next_primary)
                .bind(schema.id)
                .execute(&mut *tx)
                .await?;
        }

        tx.commit().await?;
        Ok(())
    }

    async fn drop_table(&self, table_name: &str) -> Result<()> {
        validate_table_name(table_name)?;
        let mut tx = self.begin_immediate().await?;
        let res = sqlx::query("DELETE FROM _tb_tables WHERE name = ?1")
            .bind(table_name)
            .execute(&mut *tx)
            .await?;
        if res.rows_affected() == 0 {
            return Err(CoreError::UnknownTable(table_name.to_string()));
        }
        tx.commit().await?;
        Ok(())
    }

    async fn update_table_meta(
        &self,
        table_name: &str,
        display_name: &str,
        tree_enabled: bool,
    ) -> Result<()> {
        validate_table_name(table_name)?;
        let trimmed = display_name.trim();
        if trimmed.is_empty() {
            return Err(CoreError::InvalidValue {
                column: "display_name".to_string(),
                expected: "non-empty string".to_string(),
                detail: "table display name cannot be empty".to_string(),
            });
        }
        let mut tx = self.begin_immediate().await?;
        let now = Utc::now().to_rfc3339();
        let res = sqlx::query(
            "UPDATE _tb_tables SET display_name = ?1, tree_enabled = ?2, updated_at = ?3 WHERE name = ?4",
        )
        .bind(trimmed)
        .bind(if tree_enabled { 1i64 } else { 0i64 })
        .bind(&now)
        .bind(table_name)
        .execute(&mut *tx)
        .await?;
        if res.rows_affected() == 0 {
            return Err(CoreError::UnknownTable(table_name.to_string()));
        }
        tx.commit().await?;
        Ok(())
    }

    async fn upsert_formula_column(
        &self,
        table_name: &str,
        col_name: &str,
        display_name: &str,
        formula_expr: &str,
        unit: Option<String>,
    ) -> Result<ColumnSchema> {
        validate_table_name(table_name)?;
        validate_column_name(col_name)?;
        let expr = formula_expr.trim();
        if expr.is_empty() {
            return Err(CoreError::FormulaError {
                column: col_name.to_string(),
                detail: "formula expression cannot be empty".to_string(),
            });
        }
        let mut tx = self.begin_immediate().await?;
        let schema = load_table_schema_conn(&mut tx, table_name).await?;

        if let Some(existing) = schema.column_by_name(col_name).cloned() {
            if !existing.is_formula {
                return Err(CoreError::ConstraintViolation(format!(
                    "column `{col_name}` in table `{table_name}` is a physical column, not a formula column"
                )));
            }
            let mut next_opts = existing.options.clone();
            if let Some(u) = unit {
                next_opts.unit = if u.trim().is_empty() { None } else { Some(u) };
            }
            let next_version = existing.formula_version + 1;
            let opts_json = serde_json::to_string(&next_opts)?;
            sqlx::query(
                r#"
                UPDATE _tb_columns
                SET display_name = ?1, formula_expr = ?2, formula_version = ?3, options_json = ?4
                WHERE id = ?5
                "#,
            )
            .bind(display_name)
            .bind(expr)
            .bind(next_version)
            .bind(&opts_json)
            .bind(existing.id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(ColumnSchema {
                display_name: display_name.to_string(),
                formula_expr: Some(expr.to_string()),
                formula_version: next_version,
                options: next_opts,
                ..existing
            });
        }

        let next_pos = schema
            .columns
            .iter()
            .map(|c| c.position)
            .max()
            .unwrap_or(-1)
            + 1;
        let opts = ColumnOptions {
            unit: unit.filter(|u| !u.trim().is_empty()),
            ..Default::default()
        };
        let opts_json = serde_json::to_string(&opts)?;
        let res = sqlx::query(
            r#"
            INSERT INTO _tb_columns
                (table_id, name, display_name, col_type, is_formula, formula_expr, formula_version, options_json, width_px, position)
            VALUES (?1, ?2, ?3, 'formula', 1, ?4, 1, ?5, 160.0, ?6)
            "#,
        )
        .bind(schema.id)
        .bind(col_name)
        .bind(display_name)
        .bind(expr)
        .bind(&opts_json)
        .bind(next_pos)
        .execute(&mut *tx)
        .await?;
        let col_id = res.last_insert_rowid();
        tx.commit().await?;

        Ok(ColumnSchema {
            id: col_id,
            table_id: schema.id,
            name: col_name.to_string(),
            display_name: display_name.to_string(),
            col_type: ColType::Formula,
            is_formula: true,
            formula_expr: Some(expr.to_string()),
            formula_version: 1,
            options: opts,
            width_px: 160.0,
            position: next_pos,
        })
    }

    async fn delete_formula_column(&self, table_name: &str, col_name: &str) -> Result<bool> {
        validate_table_name(table_name)?;
        validate_column_name(col_name)?;
        let mut tx = self.begin_immediate().await?;
        let schema = load_table_schema_conn(&mut tx, table_name).await?;
        let res = sqlx::query(
            "DELETE FROM _tb_columns WHERE table_id = ?1 AND name = ?2 AND is_formula = 1",
        )
        .bind(schema.id)
        .bind(col_name)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(res.rows_affected() > 0)
    }

    // -----------------------------------------------------------------------
    // Row CRUD & Tree Operations
    // -----------------------------------------------------------------------

    async fn create_row(
        &self,
        schema: &TableSchema,
        values: &BTreeMap<String, CellValue>,
        parent_id: Option<RowId>,
        sort_order: f64,
    ) -> Result<RowData> {
        let mut tx = self.begin_immediate().await?;
        let fresh_schema = load_table_schema_conn(&mut tx, &schema.name).await?;
        let row = create_row_tx(
            &mut tx,
            &fresh_schema,
            values,
            parent_id,
            sort_order,
            &self.default_audit,
            true,
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    async fn update_row(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        patch: &BTreeMap<String, CellValue>,
        expected_row_version: i64,
    ) -> Result<RowData> {
        let mut tx = self.begin_immediate().await?;
        let fresh_schema = load_table_schema_conn(&mut tx, &schema.name).await?;
        let row = update_row_tx(
            &mut tx,
            &fresh_schema,
            row_id,
            patch,
            Some(expected_row_version),
            &self.default_audit,
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    async fn adjust_numeric(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        column_name: &str,
        delta: f64,
        min_value: Option<f64>,
        max_value: Option<f64>,
    ) -> Result<RowData> {
        let mut tx = self.begin_immediate().await?;
        let fresh_schema = load_table_schema_conn(&mut tx, &schema.name).await?;
        let row = adjust_numeric_tx(
            &mut tx,
            &fresh_schema,
            row_id,
            column_name,
            delta,
            min_value,
            max_value,
            &self.default_audit,
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    async fn move_node(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        new_sort_order: f64,
    ) -> Result<RowData> {
        self.move_node_with_rebalance(schema, row_id, new_parent_id, new_sort_order, &[])
            .await
    }

    async fn move_node_with_rebalance(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        new_sort_order: f64,
        sibling_rebalance: &[(RowId, f64)],
    ) -> Result<RowData> {
        let mut tx = self.begin_immediate().await?;
        let fresh_schema = load_table_schema_conn(&mut tx, &schema.name).await?;
        let row = move_node_tx(
            &mut tx,
            &fresh_schema,
            row_id,
            new_parent_id,
            new_sort_order,
            sibling_rebalance,
            &self.default_audit,
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    async fn delete_row(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        policy: ChildDeletePolicy,
    ) -> Result<u64> {
        let mut tx = self.begin_immediate().await?;
        let fresh_schema = load_table_schema_conn(&mut tx, &schema.name).await?;
        let deleted =
            delete_row_tx(&mut tx, &fresh_schema, row_id, policy, &self.default_audit).await?;
        tx.commit().await?;
        Ok(deleted)
    }

    async fn fetch_row_by_id(
        &self,
        schema: &TableSchema,
        row_id: RowId,
    ) -> Result<Option<RowData>> {
        let mut conn = self.pool.acquire().await?;
        let fresh_schema = load_table_schema_conn(&mut conn, &schema.name).await?;
        fetch_row_conn(&mut conn, &fresh_schema, row_id).await
    }

    async fn fetch_rows_by_ids(
        &self,
        schema: &TableSchema,
        row_ids: &[RowId],
    ) -> Result<Vec<RowData>> {
        if row_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = self.pool.acquire().await?;
        let fresh_schema = load_table_schema_conn(&mut conn, &schema.name).await?;
        let mut out = Vec::with_capacity(row_ids.len());
        let mut seen = HashSet::with_capacity(row_ids.len());
        for &rid in row_ids {
            if seen.insert(rid)
                && let Some(row) = fetch_row_conn(&mut conn, &fresh_schema, rid).await?
            {
                out.push(row);
            }
        }
        Ok(out)
    }

    async fn query_subtree_ids(
        &self,
        table_name: &str,
        root_id: Option<RowId>,
        max_depth: Option<u32>,
    ) -> Result<Vec<(RowId, u32)>> {
        validate_table_name(table_name)?;
        let mut conn = self.pool.acquire().await?;
        let schema = load_table_schema_conn(&mut conn, table_name).await?;
        let raw = sqlx::query(
            "SELECT id, parent_id, sort_order FROM _tb_rows WHERE table_id = ?1 ORDER BY sort_order ASC, id ASC",
        )
        .bind(schema.id)
        .fetch_all(&mut *conn)
        .await?;

        let mut exists = HashSet::with_capacity(raw.len());
        let mut children_by_parent: HashMap<Option<RowId>, Vec<(RowId, f64)>> = HashMap::new();
        for r in raw {
            let id: RowId = r.get("id");
            let parent_id: Option<RowId> = r.get("parent_id");
            let sort_order: f64 = r.get("sort_order");
            exists.insert(id);
            children_by_parent
                .entry(parent_id)
                .or_default()
                .push((id, sort_order));
        }

        let mut queue: VecDeque<(RowId, u32)> = VecDeque::new();
        if let Some(rid) = root_id {
            if exists.contains(&rid) {
                queue.push_back((rid, 0));
            }
        } else if let Some(roots) = children_by_parent.get(&None) {
            for &(rid, _) in roots {
                queue.push_back((rid, 0));
            }
        }

        let mut out = Vec::new();
        let mut visited = HashSet::new();
        while let Some((rid, depth)) = queue.pop_front() {
            if !visited.insert(rid) {
                continue;
            }
            out.push((rid, depth));
            if max_depth.is_some_and(|m| depth >= m) {
                continue;
            }
            if let Some(children) = children_by_parent.get(&Some(rid)) {
                for &(cid, _) in children {
                    queue.push_back((cid, depth + 1));
                }
            }
        }
        Ok(out)
    }

    async fn restore_rows(
        &self,
        schema: &TableSchema,
        rows: &[RowData],
        reparented_children: &[(RowId, Option<RowId>, Option<RowId>)],
    ) -> Result<Vec<RowData>> {
        let mut tx = self.begin_immediate().await?;
        let fresh_schema = load_table_schema_conn(&mut tx, &schema.name).await?;
        let restored = restore_rows_tx(
            &mut tx,
            &fresh_schema,
            rows,
            reparented_children,
            &self.default_audit,
        )
        .await?;
        tx.commit().await?;
        Ok(restored)
    }

    // -----------------------------------------------------------------------
    // Atomic Batch, Import & Paste Operations
    // -----------------------------------------------------------------------

    async fn batch_write_rows(
        &self,
        table_name: &str,
        ops: &[BatchRowOp],
        audit_override: Option<&AuditContext>,
    ) -> Result<BatchWriteResult> {
        validate_table_name(table_name)?;
        validate_batch_ops_structure(ops)?;

        let mut tx = self.begin_immediate().await?;
        let schema = load_table_schema_conn(&mut tx, table_name).await?;

        let mut audit = audit_override
            .cloned()
            .unwrap_or_else(|| self.default_audit.clone());
        let batch_id = Self::alloc_batch_id(audit.batch_id.as_deref());
        audit.batch_id = Some(batch_id.clone());

        let mut ref_map: BTreeMap<String, RowId> = BTreeMap::new();
        let mut results: Vec<BatchOpResult> = Vec::with_capacity(ops.len());

        for (op_index, op) in ops.iter().enumerate() {
            match op {
                BatchRowOp::Create {
                    client_ref,
                    parent_id,
                    parent_ref,
                    sort_order,
                    values,
                } => {
                    let resolved_parent = match (parent_id, parent_ref) {
                        (Some(pid), None) => {
                            if !row_exists_tx(&mut tx, schema.id, *pid).await? {
                                return Err(CoreError::ConstraintViolation(format!(
                                    "batch op #{op_index}: parent_id {pid} does not exist in table `{table_name}`"
                                )));
                            }
                            Some(*pid)
                        }
                        (None, Some(pref)) => {
                            let pid = *ref_map.get(pref.trim()).ok_or_else(|| {
                                CoreError::ConstraintViolation(format!(
                                    "batch op #{op_index}: unknown parent_ref `{pref}`"
                                ))
                            })?;
                            Some(pid)
                        }
                        (None, None) => None,
                        (Some(_), Some(_)) => {
                            unreachable!("validated by validate_batch_ops_structure")
                        }
                    };
                    let typed = parse_json_values_strict(&schema, values)
                        .map_err(|e| prefix_batch_err(op_index, e))?;
                    let order = match sort_order {
                        Some(o) => *o,
                        None => next_sort_order_tx(&mut tx, schema.id, resolved_parent).await?,
                    };
                    let row = create_row_tx(
                        &mut tx,
                        &schema,
                        &typed,
                        resolved_parent,
                        order,
                        &audit,
                        true,
                    )
                    .await
                    .map_err(|e| prefix_batch_err(op_index, e))?;

                    let trimmed_ref = client_ref.as_deref().map(|r| r.trim().to_string());
                    if let Some(ref key) = trimmed_ref {
                        ref_map.insert(key.clone(), row.id);
                    }
                    results.push(BatchOpResult {
                        op_index,
                        op: "create".to_string(),
                        client_ref: trimmed_ref,
                        row_id: Some(row.id),
                        row_version: Some(row.row_version),
                        deleted_count: None,
                    });
                }
                BatchRowOp::Update {
                    id,
                    client_ref,
                    expected_row_version,
                    patch,
                } => {
                    let row_id =
                        resolve_batch_target_id(op_index, *id, client_ref.as_deref(), &ref_map)?;
                    let typed = parse_json_values_strict(&schema, patch)
                        .map_err(|e| prefix_batch_err(op_index, e))?;
                    let row = if typed.is_empty() {
                        fetch_row_conn(&mut tx, &schema, row_id)
                            .await?
                            .ok_or_else(|| {
                                CoreError::ConstraintViolation(format!(
                                    "batch op #{op_index}: row {row_id} not found in table `{table_name}`"
                                ))
                            })?
                    } else {
                        let ver = match expected_row_version {
                            Some(v) => Some(*v),
                            None => Some(
                                fetch_row_conn(&mut tx, &schema, row_id)
                                    .await?
                                    .ok_or_else(|| {
                                        CoreError::ConstraintViolation(format!(
                                            "batch op #{op_index}: row {row_id} not found in table `{table_name}`"
                                        ))
                                    })?
                                    .row_version,
                            ),
                        };
                        update_row_tx(&mut tx, &schema, row_id, &typed, ver, &audit)
                            .await
                            .map_err(|e| prefix_batch_err(op_index, e))?
                    };
                    results.push(BatchOpResult {
                        op_index,
                        op: "update".to_string(),
                        client_ref: client_ref.as_deref().map(|r| r.trim().to_string()),
                        row_id: Some(row.id),
                        row_version: Some(row.row_version),
                        deleted_count: None,
                    });
                }
                BatchRowOp::Delete { id, child_policy } => {
                    let deleted = delete_row_tx(&mut tx, &schema, *id, *child_policy, &audit)
                        .await
                        .map_err(|e| prefix_batch_err(op_index, e))?;
                    results.push(BatchOpResult {
                        op_index,
                        op: "delete".to_string(),
                        client_ref: None,
                        row_id: Some(*id),
                        row_version: None,
                        deleted_count: Some(deleted),
                    });
                }
                BatchRowOp::MoveNode {
                    id,
                    client_ref,
                    new_parent_id,
                    new_parent_ref,
                    new_sort_order,
                } => {
                    let row_id =
                        resolve_batch_target_id(op_index, *id, client_ref.as_deref(), &ref_map)?;
                    let resolved_parent = match (new_parent_id, new_parent_ref) {
                        (Some(pid), None) => {
                            if !row_exists_tx(&mut tx, schema.id, *pid).await? {
                                return Err(CoreError::ConstraintViolation(format!(
                                    "batch op #{op_index}: new_parent_id {pid} does not exist in table `{table_name}`"
                                )));
                            }
                            Some(*pid)
                        }
                        (None, Some(pref)) => {
                            let pid = *ref_map.get(pref.trim()).ok_or_else(|| {
                                CoreError::ConstraintViolation(format!(
                                    "batch op #{op_index}: unknown new_parent_ref `{pref}`"
                                ))
                            })?;
                            Some(pid)
                        }
                        (None, None) => None,
                        (Some(_), Some(_)) => {
                            unreachable!("validated by validate_batch_ops_structure")
                        }
                    };
                    let order = match new_sort_order {
                        Some(o) => *o,
                        None => next_sort_order_tx(&mut tx, schema.id, resolved_parent).await?,
                    };
                    let row = move_node_tx(
                        &mut tx,
                        &schema,
                        row_id,
                        resolved_parent,
                        order,
                        &[],
                        &audit,
                    )
                    .await
                    .map_err(|e| prefix_batch_err(op_index, e))?;
                    results.push(BatchOpResult {
                        op_index,
                        op: "move_node".to_string(),
                        client_ref: client_ref.as_deref().map(|r| r.trim().to_string()),
                        row_id: Some(row.id),
                        row_version: Some(row.row_version),
                        deleted_count: None,
                    });
                }
                BatchRowOp::AdjustNumeric {
                    id,
                    client_ref,
                    column,
                    delta,
                    min_value,
                    max_value,
                } => {
                    let row_id =
                        resolve_batch_target_id(op_index, *id, client_ref.as_deref(), &ref_map)?;
                    let row = adjust_numeric_tx(
                        &mut tx, &schema, row_id, column, *delta, *min_value, *max_value, &audit,
                    )
                    .await
                    .map_err(|e| prefix_batch_err(op_index, e))?;
                    results.push(BatchOpResult {
                        op_index,
                        op: "adjust_numeric".to_string(),
                        client_ref: client_ref.as_deref().map(|r| r.trim().to_string()),
                        row_id: Some(row.id),
                        row_version: Some(row.row_version),
                        deleted_count: None,
                    });
                }
            }
        }

        tx.commit().await?;
        Ok(BatchWriteResult {
            table: table_name.to_string(),
            batch_id,
            applied_count: results.len(),
            ref_map,
            results,
            trigger_warnings: Vec::new(),
        })
    }

    async fn import_rows_atomic(
        &self,
        schema: &TableSchema,
        plan: &ImportCommitPlan,
        audit_override: Option<&AuditContext>,
    ) -> Result<ImportCommitResult> {
        if plan.rows.is_empty() {
            return Err(CoreError::InvalidValue {
                column: "rows".to_string(),
                expected: format!("1..={MAX_IMPORT_ROWS} rows"),
                detail: "import plan contains no rows".to_string(),
            });
        }
        if plan.rows.len() > MAX_IMPORT_ROWS {
            return Err(CoreError::InvalidValue {
                column: "rows".to_string(),
                expected: format!("at most {MAX_IMPORT_ROWS} rows"),
                detail: format!("import plan has {} rows", plan.rows.len()),
            });
        }

        let mut tx = self.begin_immediate().await?;
        let fresh_schema = load_table_schema_conn(&mut tx, &schema.name).await?;

        let mut audit = audit_override
            .cloned()
            .unwrap_or_else(|| self.default_audit.clone());
        let batch_id = Self::alloc_batch_id(audit.batch_id.as_deref());
        audit.batch_id = Some(batch_id.clone());

        let mut source_key_to_id: HashMap<String, RowId> = HashMap::new();
        let mut inserted_rows = Vec::with_capacity(plan.rows.len());

        for planned in &plan.rows {
            let parent_id = if plan.restore_hierarchy {
                match planned.parent_source_key.as_deref() {
                    Some(pk) => Some(*source_key_to_id.get(pk).ok_or_else(|| {
                        CoreError::ConstraintViolation(format!(
                            "import line {}: unresolved parent source key `{pk}`",
                            planned.source_line
                        ))
                    })?),
                    None => None,
                }
            } else {
                None
            };
            let sort_order = next_sort_order_tx(&mut tx, fresh_schema.id, parent_id).await?;
            let row = create_row_tx(
                &mut tx,
                &fresh_schema,
                &planned.values,
                parent_id,
                sort_order,
                &audit,
                true,
            )
            .await?;
            if let Some(ref key) = planned.source_key {
                source_key_to_id.insert(key.clone(), row.id);
            }
            inserted_rows.push(row);
        }

        tx.commit().await?;
        Ok(ImportCommitResult {
            table: schema.name.clone(),
            batch_id,
            inserted_count: inserted_rows.len(),
            inserted_rows,
            trigger_warnings: Vec::new(),
        })
    }

    async fn delete_rows_by_ids(
        &self,
        schema: &TableSchema,
        root_ids: &[RowId],
        policy: ChildDeletePolicy,
        audit_override: Option<&AuditContext>,
    ) -> Result<u64> {
        if root_ids.is_empty() {
            return Ok(0);
        }
        let mut tx = self.begin_immediate().await?;
        let fresh_schema = load_table_schema_conn(&mut tx, &schema.name).await?;
        let mut audit = audit_override
            .cloned()
            .unwrap_or_else(|| self.default_audit.clone());
        audit.batch_id = Some(Self::alloc_batch_id(audit.batch_id.as_deref()));

        let mut total = 0u64;
        for &rid in root_ids {
            total += delete_row_tx(&mut tx, &fresh_schema, rid, policy, &audit).await?;
        }
        tx.commit().await?;
        Ok(total)
    }

    async fn paste_rows_atomic(
        &self,
        schema: &TableSchema,
        plan: &PasteCommitPlan,
        audit_override: Option<&AuditContext>,
    ) -> Result<PasteCommitResult> {
        let total_rows = plan.updates.len() + plan.inserts.len();
        if total_rows == 0 {
            return Err(CoreError::InvalidValue {
                column: "rows".to_string(),
                expected: format!("1..={MAX_PASTE_ROWS} rows"),
                detail: "paste plan contains no updates or inserts".to_string(),
            });
        }
        if total_rows > MAX_PASTE_ROWS {
            return Err(CoreError::InvalidValue {
                column: "rows".to_string(),
                expected: format!("at most {MAX_PASTE_ROWS} rows"),
                detail: format!("paste plan has {total_rows} rows"),
            });
        }

        let mut tx = self.begin_immediate().await?;
        let fresh_schema = load_table_schema_conn(&mut tx, &schema.name).await?;
        let mut audit = audit_override
            .cloned()
            .unwrap_or_else(|| self.default_audit.clone());
        let batch_id = Self::alloc_batch_id(audit.batch_id.as_deref());
        audit.batch_id = Some(batch_id.clone());

        let mut updated_rows = Vec::with_capacity(plan.updates.len());
        for upd in &plan.updates {
            if upd.patch.is_empty() {
                continue;
            }
            let row = update_row_tx(
                &mut tx,
                &fresh_schema,
                upd.row_id,
                &upd.patch,
                Some(upd.expected_row_version),
                &audit,
            )
            .await?;
            updated_rows.push(row);
        }

        let mut inserted_rows = Vec::with_capacity(plan.inserts.len());
        for ins in &plan.inserts {
            let sort_order = next_sort_order_tx(&mut tx, fresh_schema.id, None).await?;
            let row = create_row_tx(
                &mut tx,
                &fresh_schema,
                &ins.values,
                None,
                sort_order,
                &audit,
                true,
            )
            .await?;
            inserted_rows.push(row);
        }

        tx.commit().await?;
        Ok(PasteCommitResult {
            table: schema.name.clone(),
            batch_id,
            updated_rows,
            inserted_rows,
            trigger_warnings: Vec::new(),
        })
    }

    async fn apply_paste_undo_redo_atomic(
        &self,
        schema: &TableSchema,
        updates: &[(RowId, BTreeMap<String, CellValue>)],
        delete_ids: &[RowId],
        restore_rows: &[RowData],
        audit_override: Option<&AuditContext>,
    ) -> Result<PasteUndoRedoResult> {
        let mut tx = self.begin_immediate().await?;
        let fresh_schema = load_table_schema_conn(&mut tx, &schema.name).await?;
        let mut audit = audit_override
            .cloned()
            .unwrap_or_else(|| self.default_audit.clone());
        audit.batch_id = Some(Self::alloc_batch_id(audit.batch_id.as_deref()));

        let mut updated_rows = Vec::with_capacity(updates.len());
        for (row_id, patch) in updates {
            if patch.is_empty() {
                continue;
            }
            if row_exists_tx(&mut tx, fresh_schema.id, *row_id).await? {
                let row =
                    update_row_tx(&mut tx, &fresh_schema, *row_id, patch, None, &audit).await?;
                updated_rows.push(row);
            }
        }

        let mut deleted_count = 0u64;
        for &rid in delete_ids {
            deleted_count +=
                delete_row_tx(&mut tx, &fresh_schema, rid, ChildDeletePolicy::Cascade, &audit)
                    .await?;
        }

        let restored_rows =
            restore_rows_tx(&mut tx, &fresh_schema, restore_rows, &[], &audit).await?;

        tx.commit().await?;
        Ok(PasteUndoRedoResult {
            updated_rows,
            restored_rows,
            deleted_count,
        })
    }

    // -----------------------------------------------------------------------
    // Views
    // -----------------------------------------------------------------------

    async fn list_views(&self, table_name: &str) -> Result<Vec<ViewDef>> {
        validate_table_name(table_name)?;
        let mut tx = self.begin_immediate().await?;
        let schema = load_table_schema_conn(&mut tx, table_name).await?;
        let mut views = load_views_conn(&mut tx, schema.id).await?;
        if views.is_empty() {
            let default_type = if schema.tree_enabled {
                ViewType::TreeGrid
            } else {
                ViewType::Grid
            };
            let config = ViewConfig::default();
            let config_json = serde_json::to_string(&config)?;
            let res = sqlx::query(
                "INSERT INTO _tb_views (table_id, name, view_type, config_json, position) VALUES (?1, 'Default', ?2, ?3, 0)",
            )
            .bind(schema.id)
            .bind(default_type.as_str())
            .bind(&config_json)
            .execute(&mut *tx)
            .await?;
            views.push(ViewDef {
                id: res.last_insert_rowid(),
                table_id: schema.id,
                name: "Default".to_string(),
                view_type: default_type,
                config,
                position: 0,
            });
        }
        tx.commit().await?;
        Ok(views)
    }

    async fn get_view(&self, view_id: i64) -> Result<ViewDef> {
        let row = sqlx::query(
            "SELECT id, table_id, name, view_type, config_json, position FROM _tb_views WHERE id = ?1",
        )
        .bind(view_id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| CoreError::ConstraintViolation(format!("view {view_id} not found")))?;
        row_to_view_def(&row)
    }

    async fn create_view(
        &self,
        table_name: &str,
        name: &str,
        view_type: ViewType,
        config: &ViewConfig,
    ) -> Result<ViewDef> {
        validate_table_name(table_name)?;
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(CoreError::InvalidValue {
                column: "name".to_string(),
                expected: "non-empty string".to_string(),
                detail: "view name cannot be empty".to_string(),
            });
        }
        let mut tx = self.begin_immediate().await?;
        let schema = load_table_schema_conn(&mut tx, table_name).await?;
        let existing = load_views_conn(&mut tx, schema.id).await?;
        if existing.iter().any(|v| v.name == trimmed) {
            return Err(CoreError::ConstraintViolation(format!(
                "view `{trimmed}` already exists on table `{table_name}`"
            )));
        }
        let next_pos = existing.iter().map(|v| v.position).max().unwrap_or(-1) + 1;
        let config_json = serde_json::to_string(config)?;
        let res = sqlx::query(
            "INSERT INTO _tb_views (table_id, name, view_type, config_json, position) VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(schema.id)
        .bind(trimmed)
        .bind(view_type.as_str())
        .bind(&config_json)
        .bind(next_pos)
        .execute(&mut *tx)
        .await?;
        let id = res.last_insert_rowid();
        tx.commit().await?;

        Ok(ViewDef {
            id,
            table_id: schema.id,
            name: trimmed.to_string(),
            view_type,
            config: config.clone(),
            position: next_pos,
        })
    }

    async fn update_view(
        &self,
        view_id: i64,
        name: Option<&str>,
        view_type: Option<ViewType>,
        config: Option<&ViewConfig>,
    ) -> Result<ViewDef> {
        let mut tx = self.begin_immediate().await?;
        let row = sqlx::query(
            "SELECT id, table_id, name, view_type, config_json, position FROM _tb_views WHERE id = ?1",
        )
        .bind(view_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| CoreError::ConstraintViolation(format!("view {view_id} not found")))?;
        let mut view = row_to_view_def(&row)?;

        if let Some(n) = name {
            let trimmed = n.trim();
            if trimmed.is_empty() {
                return Err(CoreError::InvalidValue {
                    column: "name".to_string(),
                    expected: "non-empty string".to_string(),
                    detail: "view name cannot be empty".to_string(),
                });
            }
            let dup: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM _tb_views WHERE table_id = ?1 AND name = ?2 AND id != ?3",
            )
            .bind(view.table_id)
            .bind(trimmed)
            .bind(view_id)
            .fetch_optional(&mut *tx)
            .await?;
            if dup.is_some() {
                return Err(CoreError::ConstraintViolation(format!(
                    "view `{trimmed}` already exists"
                )));
            }
            view.name = trimmed.to_string();
        }

        if let Some(vt) = view_type {
            view.view_type = vt;
        }
        if let Some(incoming) = config {
            let existing_extra = view.config.extra.clone();
            let mut merged = incoming.clone();
            for (k, v) in existing_extra {
                merged.extra.entry(k).or_insert(v);
            }
            view.config = merged;
        }

        let config_json = serde_json::to_string(&view.config)?;
        sqlx::query(
            "UPDATE _tb_views SET name = ?1, view_type = ?2, config_json = ?3 WHERE id = ?4",
        )
        .bind(&view.name)
        .bind(view.view_type.as_str())
        .bind(&config_json)
        .bind(view_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(view)
    }

    async fn delete_view(&self, view_id: i64) -> Result<()> {
        let mut tx = self.begin_immediate().await?;
        let table_id: Option<i64> =
            sqlx::query_scalar("SELECT table_id FROM _tb_views WHERE id = ?1")
                .bind(view_id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(table_id) = table_id else {
            return Err(CoreError::ConstraintViolation(format!(
                "view {view_id} not found"
            )));
        };
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _tb_views WHERE table_id = ?1")
            .bind(table_id)
            .fetch_one(&mut *tx)
            .await?;
        if count <= 1 {
            return Err(CoreError::ConstraintViolation(
                "cannot delete the last remaining view of a table".to_string(),
            ));
        }
        sqlx::query("DELETE FROM _tb_views WHERE id = ?1")
            .bind(view_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn reorder_views(&self, table_name: &str, view_ids: &[i64]) -> Result<Vec<ViewDef>> {
        validate_table_name(table_name)?;
        let mut tx = self.begin_immediate().await?;
        let schema = load_table_schema_conn(&mut tx, table_name).await?;
        let existing = load_views_conn(&mut tx, schema.id).await?;
        let existing_ids: Vec<i64> = existing.iter().map(|v| v.id).collect();
        crate::store::validate_view_reorder_ids(table_name, &existing_ids, view_ids)?;

        for (pos, &vid) in view_ids.iter().enumerate() {
            let pos_i32 = i32::try_from(pos).map_err(|_| {
                CoreError::ConstraintViolation("view position overflow".to_string())
            })?;
            sqlx::query(
                "UPDATE _tb_views SET position = ?1 WHERE id = ?2 AND table_id = ?3 AND position != ?1",
            )
            .bind(pos_i32)
            .bind(vid)
            .bind(schema.id)
            .execute(&mut *tx)
            .await?;
        }

        let updated = load_views_conn(&mut tx, schema.id).await?;
        tx.commit().await?;
        Ok(updated)
    }

    // -----------------------------------------------------------------------
    // Page Layouts & Widget Links
    // -----------------------------------------------------------------------

    async fn save_page_layout(
        &self,
        name: &str,
        dock_state_json: &serde_json::Value,
    ) -> Result<PageLayout> {
        let mut tx = self.begin_immediate().await?;
        let json_str = serde_json::to_string(dock_state_json)?;
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        sqlx::query(
            r#"
            INSERT INTO _tb_pages (name, dock_state_json, updated_at)
            VALUES (?1, ?2, ?3)
            ON CONFLICT(name) DO UPDATE SET
                dock_state_json = excluded.dock_state_json,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(name)
        .bind(&json_str)
        .bind(&now_str)
        .execute(&mut *tx)
        .await?;
        let id: i64 = sqlx::query_scalar("SELECT id FROM _tb_pages WHERE name = ?1")
            .bind(name)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(PageLayout {
            id,
            name: name.to_string(),
            dock_state_json: dock_state_json.clone(),
            updated_at: now,
        })
    }

    async fn load_page_layout(&self, name: &str) -> Result<Option<PageLayout>> {
        let row = sqlx::query(
            "SELECT id, name, dock_state_json, updated_at FROM _tb_pages WHERE name = ?1",
        )
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(r) => {
                let raw: String = r.get("dock_state_json");
                let dock_state_json: serde_json::Value = serde_json::from_str(&raw)?;
                let updated_str: String = r.get("updated_at");
                Ok(Some(PageLayout {
                    id: r.get("id"),
                    name: r.get("name"),
                    dock_state_json,
                    updated_at: parse_utc_timestamp(&updated_str),
                }))
            }
            None => Ok(None),
        }
    }

    async fn list_widget_links(&self, page_id: i64) -> Result<Vec<WidgetLink>> {
        let rows = sqlx::query(
            r#"
            SELECT id, page_id, source_widget_id, target_widget_id, link_kind, target_column_name
            FROM _tb_widget_links
            WHERE page_id = ?1
            ORDER BY id ASC
            "#,
        )
        .bind(page_id)
        .fetch_all(&self.pool)
        .await?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let kind_str: String = r.get("link_kind");
            out.push(WidgetLink {
                id: r.get("id"),
                page_id: r.get("page_id"),
                source_widget_id: r.get("source_widget_id"),
                target_widget_id: r.get("target_widget_id"),
                link_kind: WidgetLinkKind::parse(&kind_str)?,
                target_column_name: r.get("target_column_name"),
            });
        }
        Ok(out)
    }

    async fn replace_widget_links(
        &self,
        page_id: i64,
        links: &[WidgetLink],
    ) -> Result<Vec<WidgetLink>> {
        let mut tx = self.begin_immediate().await?;
        sqlx::query("DELETE FROM _tb_widget_links WHERE page_id = ?1")
            .bind(page_id)
            .execute(&mut *tx)
            .await?;

        let mut saved = Vec::with_capacity(links.len());
        for link in links {
            let res = sqlx::query(
                r#"
                INSERT INTO _tb_widget_links
                    (page_id, source_widget_id, target_widget_id, link_kind, target_column_name)
                VALUES (?1, ?2, ?3, ?4, ?5)
                "#,
            )
            .bind(page_id)
            .bind(&link.source_widget_id)
            .bind(&link.target_widget_id)
            .bind(link.link_kind.as_str())
            .bind(&link.target_column_name)
            .execute(&mut *tx)
            .await?;
            saved.push(WidgetLink {
                id: res.last_insert_rowid(),
                page_id,
                source_widget_id: link.source_widget_id.clone(),
                target_widget_id: link.target_widget_id.clone(),
                link_kind: link.link_kind.clone(),
                target_column_name: link.target_column_name.clone(),
            });
        }
        tx.commit().await?;
        Ok(saved)
    }

    // -----------------------------------------------------------------------
    // Row-Level Audit & Rollback
    // -----------------------------------------------------------------------

    async fn list_row_history(
        &self,
        table_name: &str,
        row_id: RowId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<RowAuditEntry>> {
        validate_table_name(table_name)?;
        let capped = limit.clamp(1, 200) as i64;
        let rows = sqlx::query(
            r#"
            SELECT id, table_name, row_id, op, actor_source, actor_detail, batch_id,
                   row_version, before_data_json, after_data_json, changed_fields_json, created_at
            FROM _tb_row_audit_log
            WHERE table_name = ?1 AND row_id = ?2
            ORDER BY id DESC
            LIMIT ?3 OFFSET ?4
            "#,
        )
        .bind(table_name)
        .bind(row_id)
        .bind(capped)
        .bind(offset as i64)
        .fetch_all(&self.pool)
        .await?;

        rows.iter().map(row_to_audit_entry).collect()
    }

    async fn list_table_recent_audit(
        &self,
        table_name: &str,
        actor_filter: Option<ActorSource>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<RowAuditEntry>> {
        validate_table_name(table_name)?;
        let capped = limit.clamp(1, 200) as i64;
        let rows = if let Some(actor) = actor_filter {
            sqlx::query(
                r#"
                SELECT id, table_name, row_id, op, actor_source, actor_detail, batch_id,
                       row_version, before_data_json, after_data_json, changed_fields_json, created_at
                FROM _tb_row_audit_log
                WHERE table_name = ?1 AND actor_source = ?2
                ORDER BY id DESC
                LIMIT ?3 OFFSET ?4
                "#,
            )
            .bind(table_name)
            .bind(actor.as_str())
            .bind(capped)
            .bind(offset as i64)
            .fetch_all(&self.pool)
            .await?
        } else {
            sqlx::query(
                r#"
                SELECT id, table_name, row_id, op, actor_source, actor_detail, batch_id,
                       row_version, before_data_json, after_data_json, changed_fields_json, created_at
                FROM _tb_row_audit_log
                WHERE table_name = ?1
                ORDER BY id DESC
                LIMIT ?2 OFFSET ?3
                "#,
            )
            .bind(table_name)
            .bind(capped)
            .bind(offset as i64)
            .fetch_all(&self.pool)
            .await?
        };
        rows.iter().map(row_to_audit_entry).collect()
    }

    async fn get_audit_entry(&self, audit_id: i64) -> Result<Option<RowAuditEntry>> {
        let row = sqlx::query(
            r#"
            SELECT id, table_name, row_id, op, actor_source, actor_detail, batch_id,
                   row_version, before_data_json, after_data_json, changed_fields_json, created_at
            FROM _tb_row_audit_log
            WHERE id = ?1
            "#,
        )
        .bind(audit_id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(row_to_audit_entry).transpose()
    }

    async fn rollback_row_to_audit(
        &self,
        audit_id: i64,
        detail: Option<&str>,
    ) -> Result<RollbackResult> {
        let mut tx = self.begin_immediate().await?;
        let entry_row = sqlx::query(
            r#"
            SELECT id, table_name, row_id, op, actor_source, actor_detail, batch_id,
                   row_version, before_data_json, after_data_json, changed_fields_json, created_at
            FROM _tb_row_audit_log
            WHERE id = ?1
            "#,
        )
        .bind(audit_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| {
            CoreError::ConstraintViolation(format!("audit entry {audit_id} not found"))
        })?;
        let entry = row_to_audit_entry(&entry_row)?;
        if entry.op == crate::store::AUDIT_OP_TRIGGER_WARNING {
            return Err(CoreError::ConstraintViolation(
                "trigger_warning audit entries are informational and cannot be rolled back"
                    .to_string(),
            ));
        }
        let schema = load_table_schema_conn(&mut tx, &entry.table_name).await?;

        let mut audit_ctx = AuditContext::rollback(
            detail
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("rollback:audit#{audit_id}")),
        );
        audit_ctx.batch_id = Some(Self::alloc_batch_id(None));

        // Case A: Reverting an insertion (no `before_data`).
        let Some(before_map) = entry.before_data.as_ref() else {
            let exists = row_exists_tx(&mut tx, schema.id, entry.row_id).await?;
            if !exists {
                tx.commit().await?;
                return Ok(RollbackResult {
                    audit_id,
                    table_name: entry.table_name,
                    row_id: entry.row_id,
                    action: "noop_already_deleted".to_string(),
                    restored_row: None,
                    deleted_row_id: None,
                    skipped_columns: Vec::new(),
                    parent_reset_to_root: false,
                });
            }
            let _ = delete_row_tx(
                &mut tx,
                &schema,
                entry.row_id,
                ChildDeletePolicy::Reparent,
                &audit_ctx,
            )
            .await?;
            tx.commit().await?;
            return Ok(RollbackResult {
                audit_id,
                table_name: entry.table_name,
                row_id: entry.row_id,
                action: "deleted_inserted_row".to_string(),
                restored_row: None,
                deleted_row_id: Some(entry.row_id),
                skipped_columns: Vec::new(),
                parent_reset_to_root: false,
            });
        };

        // Case B: Reverting an update, delete, or prior rollback using `before_data`.
        let (mut parent_id, sort_order, typed_values, skipped_columns) =
            extract_audit_row_values(&schema, before_map);

        let existing_row = fetch_row_conn(&mut tx, &schema, entry.row_id).await?;
        let mut parent_reset_to_root = false;

        if let Some(pid) = parent_id {
            let parent_exists = row_exists_tx(&mut tx, schema.id, pid).await?;
            let would_cycle = if !parent_exists {
                false
            } else if existing_row.is_some() {
                would_create_cycle_tx(&mut tx, schema.id, entry.row_id, pid).await?
            } else {
                pid == entry.row_id
            };
            if !parent_exists || would_cycle {
                parent_id = None;
                parent_reset_to_root = true;
            }
        }

        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let (restored_row, action) = if let Some(before_existing) = existing_row {
            let mut next_values = before_existing.values.clone();
            for (col_name, val) in typed_values {
                if let Some(col) = schema.column_by_name(&col_name)
                    && !col.is_virtual()
                {
                    next_values.insert(col.name.clone(), val);
                }
            }
            let next_ver = before_existing.row_version + 1;
            let values_json = serialize_row_values(&schema, &next_values)?;
            sqlx::query(
                r#"
                UPDATE _tb_rows
                SET parent_id = ?1, sort_order = ?2, row_version = ?3, values_json = ?4, updated_at = ?5
                WHERE table_id = ?6 AND id = ?7
                "#,
            )
            .bind(parent_id)
            .bind(sort_order)
            .bind(next_ver)
            .bind(&values_json)
            .bind(&now_str)
            .bind(schema.id)
            .bind(entry.row_id)
            .execute(&mut *tx)
            .await?;

            let mut updated = RowData {
                id: entry.row_id,
                parent_id,
                sort_order,
                row_version: next_ver,
                values: next_values,
                created_at: before_existing.created_at,
                updated_at: now,
            };
            updated.sync_system_timestamps(&schema);
            record_audit_tx(
                &mut tx,
                &schema,
                "rollback",
                &audit_ctx,
                Some(&before_existing),
                Some(&updated),
            )
            .await?;
            (updated, "restored_values".to_string())
        } else {
            let mut values = BTreeMap::new();
            for col in &schema.columns {
                if col.is_virtual() {
                    continue;
                }
                if let Some(val) = typed_values.get(&col.name) {
                    values.insert(col.name.clone(), val.clone());
                }
            }
            let mut row = RowData {
                id: entry.row_id,
                parent_id,
                sort_order,
                row_version: 1,
                values,
                created_at: now,
                updated_at: now,
            };
            row.sync_system_timestamps(&schema);
            let values_json = serialize_row_values(&schema, &row.values)?;
            sqlx::query(
                r#"
                INSERT INTO _tb_rows
                    (table_id, id, parent_id, sort_order, row_version, values_json, created_at, updated_at)
                VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7)
                "#,
            )
            .bind(schema.id)
            .bind(row.id)
            .bind(row.parent_id)
            .bind(row.sort_order)
            .bind(&values_json)
            .bind(&now_str)
            .bind(&now_str)
            .execute(&mut *tx)
            .await?;

            bump_next_row_id_tx(&mut tx, schema.id, row.id + 1).await?;
            record_audit_tx(&mut tx, &schema, "rollback", &audit_ctx, None, Some(&row)).await?;
            (row, "recreated_row".to_string())
        };

        tx.commit().await?;
        Ok(RollbackResult {
            audit_id,
            table_name: entry.table_name,
            row_id: entry.row_id,
            action,
            restored_row: Some(restored_row),
            deleted_row_id: None,
            skipped_columns,
            parent_reset_to_root,
        })
    }

    // -----------------------------------------------------------------------
    // Seeding
    // -----------------------------------------------------------------------

    async fn record_trigger_warnings_audit(
        &self,
        table_name: &str,
        row_id: RowId,
        warnings: &[crate::formula::TriggerWarning],
        audit_override: Option<&AuditContext>,
    ) -> Result<()> {
        if warnings.is_empty() {
            return Ok(());
        }
        validate_table_name(table_name)?;
        let ctx = audit_override.unwrap_or(&self.default_audit);
        let (actor_detail, after_map, changed_fields) =
            crate::store::build_trigger_warning_audit_payload(warnings, ctx);
        let after_json = serde_json::to_string(&after_map)?;
        let changed_json = serde_json::to_string(&changed_fields)?;
        let now_str = Utc::now().to_rfc3339();
        sqlx::query(
            r#"
            INSERT INTO _tb_row_audit_log
                (table_name, row_id, op, actor_source, actor_detail, batch_id, row_version,
                 before_data_json, after_data_json, changed_fields_json, created_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, ?7, ?8, ?9)
            "#,
        )
        .bind(table_name)
        .bind(row_id)
        .bind(crate::store::AUDIT_OP_TRIGGER_WARNING)
        .bind(ctx.source.as_str())
        .bind(actor_detail.as_deref())
        .bind(ctx.batch_id.as_deref().filter(|s| !s.is_empty()))
        .bind(&after_json)
        .bind(&changed_json)
        .bind(&now_str)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn seed_sample_tables(&self) -> Result<Vec<String>> {
        let mut tx = self.begin_immediate().await?;
        let mut created = Vec::new();
        for (name, def_fn, rows_fn) in [
            (
                "suppliers",
                suppliers_table_def as fn() -> NewTableDef,
                sample_suppliers_rows as fn() -> Vec<SeedRowSpec>,
            ),
            (
                "todos",
                todos_table_def as fn() -> NewTableDef,
                sample_todos_rows as fn() -> Vec<SeedRowSpec>,
            ),
            (
                "inventory",
                inventory_table_def as fn() -> NewTableDef,
                sample_inventory_rows as fn() -> Vec<SeedRowSpec>,
            ),
        ] {
            let exists: Option<i64> =
                sqlx::query_scalar("SELECT id FROM _tb_tables WHERE name = ?1")
                    .bind(name)
                    .fetch_optional(&mut *tx)
                    .await?;
            if exists.is_none() {
                let schema = create_table_tx(&mut tx, &def_fn()).await?;
                insert_seed_rows_tx(&mut tx, &schema, rows_fn(), &self.default_audit).await?;
                created.push(name.to_string());
            }
        }
        tx.commit().await?;
        Ok(created)
    }

    async fn seed_stress_table(&self, table_name: &str, total_rows: usize) -> Result<usize> {
        validate_table_name(table_name)?;
        let mut tx = self.begin_immediate().await?;
        let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM _tb_tables WHERE name = ?1")
            .bind(table_name)
            .fetch_optional(&mut *tx)
            .await?;
        if exists.is_some() {
            tx.commit().await?;
            return Ok(0);
        }

        let def = stress_inventory_table_def(table_name, total_rows);
        let schema = create_table_tx(&mut tx, &def).await?;
        let snap = build_stress_test_snapshot(total_rows);
        let mut max_id = 0i64;
        let count = snap.rows.len();

        for row in snap.rows.into_values() {
            max_id = max_id.max(row.id);
            let values_json = serialize_row_values(&schema, &row.values)?;
            let created_str = row.created_at.to_rfc3339();
            let updated_str = row.updated_at.to_rfc3339();
            sqlx::query(
                r#"
                INSERT INTO _tb_rows
                    (table_id, id, parent_id, sort_order, row_version, values_json, created_at, updated_at)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                "#,
            )
            .bind(schema.id)
            .bind(row.id)
            .bind(row.parent_id)
            .bind(row.sort_order)
            .bind(row.row_version)
            .bind(&values_json)
            .bind(&created_str)
            .bind(&updated_str)
            .execute(&mut *tx)
            .await?;
        }
        bump_next_row_id_tx(&mut tx, schema.id, max_id + 1).await?;
        tx.commit().await?;
        Ok(count)
    }
}

// ---------------------------------------------------------------------------
// Internal Transaction Helpers
// ---------------------------------------------------------------------------

async fn create_table_tx(
    tx: &mut Transaction<'_, Sqlite>,
    def: &NewTableDef,
) -> Result<TableSchema> {
    validate_table_name(&def.name)?;
    if def.columns.is_empty() {
        return Err(CoreError::InvalidValue {
            column: "columns".to_string(),
            expected: "at least 1 column".to_string(),
            detail: "cannot create a table without columns".to_string(),
        });
    }
    let existing: Option<i64> = sqlx::query_scalar("SELECT id FROM _tb_tables WHERE name = ?1")
        .bind(&def.name)
        .fetch_optional(&mut **tx)
        .await?;
    if existing.is_some() {
        return Err(CoreError::ConstraintViolation(format!(
            "table `{}` already exists",
            def.name
        )));
    }

    let mut seen_cols = HashSet::new();
    for col in &def.columns {
        validate_column_name_for_type(&col.name, col.col_type)?;
        let effective_type = if col.is_formula || col.col_type == ColType::Formula {
            ColType::Formula
        } else {
            col.col_type
        };
        validate_column_options(&col.name, effective_type, &col.options)?;
        if !seen_cols.insert(&col.name) {
            return Err(CoreError::ConstraintViolation(format!(
                "duplicate column `{}` in table `{}`",
                col.name, def.name
            )));
        }
    }

    let now = Utc::now().to_rfc3339();
    let res = sqlx::query(
        r#"
        INSERT INTO _tb_tables (name, display_name, tree_enabled, next_row_id, created_at, updated_at)
        VALUES (?1, ?2, ?3, 1, ?4, ?5)
        "#,
    )
    .bind(&def.name)
    .bind(&def.display_name)
    .bind(if def.tree_enabled { 1i64 } else { 0i64 })
    .bind(&now)
    .bind(&now)
    .execute(&mut **tx)
    .await?;
    let table_id = res.last_insert_rowid();

    let mut columns = Vec::with_capacity(def.columns.len());
    let mut primary_col_id = None;
    for (idx, c) in def.columns.iter().enumerate() {
        let is_formula = c.is_formula || c.col_type == ColType::Formula;
        let col_type = if is_formula {
            ColType::Formula
        } else {
            c.col_type
        };
        let width_px = if c.width_px > 0.0 { c.width_px } else { 150.0 };
        let opts_json = serde_json::to_string(&c.options)?;

        let col_res = sqlx::query(
            r#"
            INSERT INTO _tb_columns
                (table_id, name, display_name, col_type, is_formula, formula_expr, formula_version, options_json, width_px, position)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8, ?9)
            "#,
        )
        .bind(table_id)
        .bind(&c.name)
        .bind(&c.display_name)
        .bind(col_type.as_str())
        .bind(if is_formula { 1i64 } else { 0i64 })
        .bind(&c.formula_expr)
        .bind(&opts_json)
        .bind(width_px as f64)
        .bind(idx as i32)
        .execute(&mut **tx)
        .await?;
        let col_id: ColId = col_res.last_insert_rowid();

        if def.primary_column_name.as_deref() == Some(c.name.as_str()) {
            primary_col_id = Some(col_id);
        }
        columns.push(ColumnSchema {
            id: col_id,
            table_id,
            name: c.name.clone(),
            display_name: c.display_name.clone(),
            col_type,
            is_formula,
            formula_expr: c.formula_expr.clone(),
            formula_version: 1,
            options: c.options.clone(),
            width_px,
            position: idx as i32,
        });
    }

    if primary_col_id.is_none() {
        primary_col_id = columns
            .iter()
            .find(|c| !c.is_virtual())
            .or_else(|| columns.first())
            .map(|c| c.id);
    }
    sqlx::query("UPDATE _tb_tables SET primary_col_id = ?1 WHERE id = ?2")
        .bind(primary_col_id)
        .bind(table_id)
        .execute(&mut **tx)
        .await?;

    let default_view_type = if def.tree_enabled {
        ViewType::TreeGrid
    } else {
        ViewType::Grid
    };
    let default_cfg_json = serde_json::to_string(&ViewConfig::default())?;
    sqlx::query(
        "INSERT INTO _tb_views (table_id, name, view_type, config_json, position) VALUES (?1, 'Default', ?2, ?3, 0)",
    )
    .bind(table_id)
    .bind(default_view_type.as_str())
    .bind(&default_cfg_json)
    .execute(&mut **tx)
    .await?;

    Ok(TableSchema {
        id: table_id,
        name: def.name.clone(),
        display_name: def.display_name.clone(),
        tree_enabled: def.tree_enabled,
        primary_col_id,
        columns,
    })
}

async fn load_table_schema_conn(
    conn: &mut SqliteConnection,
    table_name: &str,
) -> Result<TableSchema> {
    let tbl = sqlx::query(
        "SELECT id, name, display_name, tree_enabled, primary_col_id FROM _tb_tables WHERE name = ?1",
    )
    .bind(table_name)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;

    let table_id: i64 = tbl.get("id");
    let col_rows = sqlx::query(
        r#"
        SELECT id, table_id, name, display_name, col_type, is_formula, formula_expr,
               formula_version, options_json, width_px, position
        FROM _tb_columns
        WHERE table_id = ?1
        ORDER BY position ASC, id ASC
        "#,
    )
    .bind(table_id)
    .fetch_all(&mut *conn)
    .await?;

    let mut columns = Vec::with_capacity(col_rows.len());
    for r in col_rows {
        let ct_str: String = r.get("col_type");
        let opts_str: String = r.get("options_json");
        let options: ColumnOptions = serde_json::from_str(&opts_str).unwrap_or_default();
        let width_px: f64 = r.get("width_px");
        columns.push(ColumnSchema {
            id: r.get("id"),
            table_id: r.get("table_id"),
            name: r.get("name"),
            display_name: r.get("display_name"),
            col_type: ColType::parse(&ct_str)?,
            is_formula: r.get::<i64, _>("is_formula") != 0,
            formula_expr: r.get("formula_expr"),
            formula_version: r.get("formula_version"),
            options,
            width_px: width_px as f32,
            position: r.get("position"),
        });
    }

    Ok(TableSchema {
        id: table_id,
        name: tbl.get("name"),
        display_name: tbl.get("display_name"),
        tree_enabled: tbl.get::<i64, _>("tree_enabled") != 0,
        primary_col_id: tbl.get("primary_col_id"),
        columns,
    })
}

async fn load_all_rows_conn(
    conn: &mut SqliteConnection,
    schema: &TableSchema,
) -> Result<Vec<RowData>> {
    let raw = sqlx::query(
        r#"
        SELECT id, parent_id, sort_order, row_version, values_json, created_at, updated_at
        FROM _tb_rows
        WHERE table_id = ?1
        ORDER BY sort_order ASC, id ASC
        "#,
    )
    .bind(schema.id)
    .fetch_all(&mut *conn)
    .await?;

    raw.iter().map(|r| decode_row(schema, r)).collect()
}

async fn fetch_row_conn(
    conn: &mut SqliteConnection,
    schema: &TableSchema,
    row_id: RowId,
) -> Result<Option<RowData>> {
    let row = sqlx::query(
        r#"
        SELECT id, parent_id, sort_order, row_version, values_json, created_at, updated_at
        FROM _tb_rows
        WHERE table_id = ?1 AND id = ?2
        "#,
    )
    .bind(schema.id)
    .bind(row_id)
    .fetch_optional(&mut *conn)
    .await?;
    row.as_ref().map(|r| decode_row(schema, r)).transpose()
}

async fn row_exists_tx(
    tx: &mut Transaction<'_, Sqlite>,
    table_id: i64,
    row_id: RowId,
) -> Result<bool> {
    let found: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM _tb_rows WHERE table_id = ?1 AND id = ?2")
            .bind(table_id)
            .bind(row_id)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(found.is_some())
}

async fn alloc_next_row_id_tx(tx: &mut Transaction<'_, Sqlite>, table_id: i64) -> Result<RowId> {
    let next_id: RowId = sqlx::query_scalar("SELECT next_row_id FROM _tb_tables WHERE id = ?1")
        .bind(table_id)
        .fetch_one(&mut **tx)
        .await?;
    sqlx::query("UPDATE _tb_tables SET next_row_id = ?1 WHERE id = ?2")
        .bind(next_id + 1)
        .bind(table_id)
        .execute(&mut **tx)
        .await?;
    Ok(next_id)
}

async fn bump_next_row_id_tx(
    tx: &mut Transaction<'_, Sqlite>,
    table_id: i64,
    min_next: RowId,
) -> Result<()> {
    sqlx::query("UPDATE _tb_tables SET next_row_id = MAX(next_row_id, ?1) WHERE id = ?2")
        .bind(min_next)
        .bind(table_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn next_sort_order_tx(
    tx: &mut Transaction<'_, Sqlite>,
    table_id: i64,
    parent_id: Option<RowId>,
) -> Result<f64> {
    let max_order: Option<f64> = if let Some(pid) = parent_id {
        sqlx::query_scalar(
            "SELECT MAX(sort_order) FROM _tb_rows WHERE table_id = ?1 AND parent_id = ?2",
        )
        .bind(table_id)
        .bind(pid)
        .fetch_one(&mut **tx)
        .await?
    } else {
        sqlx::query_scalar(
            "SELECT MAX(sort_order) FROM _tb_rows WHERE table_id = ?1 AND parent_id IS NULL",
        )
        .bind(table_id)
        .fetch_one(&mut **tx)
        .await?
    };
    Ok(max_order.unwrap_or(0.0).max(0.0) + SORT_ORDER_STEP)
}

async fn create_row_tx(
    tx: &mut Transaction<'_, Sqlite>,
    schema: &TableSchema,
    values: &BTreeMap<String, CellValue>,
    parent_id: Option<RowId>,
    sort_order: f64,
    audit_ctx: &AuditContext,
    record_audit: bool,
) -> Result<RowData> {
    if let Some(pid) = parent_id
        && !row_exists_tx(tx, schema.id, pid).await?
    {
        return Err(CoreError::ConstraintViolation(format!(
            "parent row {pid} does not exist in table `{}`",
            schema.name
        )));
    }

    let mut clean_values = BTreeMap::new();
    for (col_name, val) in values {
        let col = schema
            .column_by_name(col_name)
            .ok_or_else(|| CoreError::UnknownColumn {
                table: schema.name.clone(),
                column: col_name.clone(),
            })?;
        if col.is_virtual() {
            return Err(CoreError::InvalidValue {
                column: col.name.clone(),
                expected: "read-only virtual column".to_string(),
                detail: format!("cannot write to virtual column `{}`", col.name),
            });
        }
        let coerced = coerce_cell_for_column(col, val)?;
        clean_values.insert(col.name.clone(), coerced);
    }

    let id = alloc_next_row_id_tx(tx, schema.id).await?;
    let now = Utc::now();
    let now_str = now.to_rfc3339();
    let values_json = serialize_row_values(schema, &clean_values)?;

    sqlx::query(
        r#"
        INSERT INTO _tb_rows
            (table_id, id, parent_id, sort_order, row_version, values_json, created_at, updated_at)
        VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7)
        "#,
    )
    .bind(schema.id)
    .bind(id)
    .bind(parent_id)
    .bind(sort_order)
    .bind(&values_json)
    .bind(&now_str)
    .bind(&now_str)
    .execute(&mut **tx)
    .await?;

    let mut row = RowData {
        id,
        parent_id,
        sort_order,
        row_version: 1,
        values: clean_values,
        created_at: now,
        updated_at: now,
    };
    row.sync_system_timestamps(schema);

    if record_audit {
        record_audit_tx(tx, schema, "insert", audit_ctx, None, Some(&row)).await?;
    }
    Ok(row)
}

async fn update_row_tx(
    tx: &mut Transaction<'_, Sqlite>,
    schema: &TableSchema,
    row_id: RowId,
    patch: &BTreeMap<String, CellValue>,
    expected_row_version: Option<i64>,
    audit_ctx: &AuditContext,
) -> Result<RowData> {
    let existing = fetch_row_conn(tx, schema, row_id).await?;
    let Some(existing) = existing else {
        return match expected_row_version {
            Some(ver) => Err(CoreError::VersionConflict {
                row_id,
                expected_version: ver,
                current_row: None,
            }),
            None => Err(CoreError::ConstraintViolation(format!(
                "row {row_id} not found in `{}`",
                schema.name
            ))),
        };
    };

    if let Some(expected) = expected_row_version
        && existing.row_version != expected
    {
        return Err(CoreError::VersionConflict {
            row_id,
            expected_version: expected,
            current_row: Some(Box::new(existing)),
        });
    }

    let mut next_values = existing.values.clone();
    for (col_name, val) in patch {
        let col = schema
            .column_by_name(col_name)
            .ok_or_else(|| CoreError::UnknownColumn {
                table: schema.name.clone(),
                column: col_name.clone(),
            })?;
        if col.is_virtual() {
            return Err(CoreError::InvalidValue {
                column: col.name.clone(),
                expected: "read-only virtual column".to_string(),
                detail: format!("cannot update virtual column `{}`", col.name),
            });
        }
        let coerced = coerce_cell_for_column(col, val)?;
        next_values.insert(col.name.clone(), coerced);
    }

    let next_ver = existing.row_version + 1;
    let now = Utc::now();
    let now_str = now.to_rfc3339();
    let values_json = serialize_row_values(schema, &next_values)?;

    sqlx::query(
        "UPDATE _tb_rows SET row_version = ?1, values_json = ?2, updated_at = ?3 WHERE table_id = ?4 AND id = ?5",
    )
    .bind(next_ver)
    .bind(&values_json)
    .bind(&now_str)
    .bind(schema.id)
    .bind(row_id)
    .execute(&mut **tx)
    .await?;

    let mut updated = RowData {
        id: row_id,
        parent_id: existing.parent_id,
        sort_order: existing.sort_order,
        row_version: next_ver,
        values: next_values,
        created_at: existing.created_at,
        updated_at: now,
    };
    updated.sync_system_timestamps(schema);

    record_audit_tx(tx, schema, "update", audit_ctx, Some(&existing), Some(&updated)).await?;
    Ok(updated)
}

#[allow(clippy::too_many_arguments)]
async fn adjust_numeric_tx(
    tx: &mut Transaction<'_, Sqlite>,
    schema: &TableSchema,
    row_id: RowId,
    column_name: &str,
    delta: f64,
    min_value: Option<f64>,
    max_value: Option<f64>,
    audit_ctx: &AuditContext,
) -> Result<RowData> {
    let col = schema
        .column_by_name(column_name)
        .ok_or_else(|| CoreError::UnknownColumn {
            table: schema.name.clone(),
            column: column_name.to_string(),
        })?
        .clone();

    if !col.col_type.is_numeric() {
        return Err(CoreError::InvalidValue {
            column: col.name.clone(),
            expected: "integer or number column".to_string(),
            detail: format!("column type is `{}`", col.col_type.as_str()),
        });
    }

    let Some(existing) = fetch_row_conn(tx, schema, row_id).await? else {
        return Err(CoreError::ConstraintViolation(format!(
            "row {row_id} not found in `{}`",
            schema.name
        )));
    };

    let next_val = match col.col_type {
        ColType::Integer => {
            if delta.fract() != 0.0 {
                return Err(CoreError::InvalidValue {
                    column: col.name.clone(),
                    expected: "integer delta".to_string(),
                    detail: format!("delta {delta} has fractional component"),
                });
            }
            let cur = match existing.values.get(&col.name) {
                Some(CellValue::Integer(i)) => *i,
                Some(CellValue::Number(n)) => *n as i64,
                _ => 0,
            };
            let candidate = cur + (delta as i64);
            if let Some(min) = min_value
                && candidate < min.ceil() as i64
            {
                return Err(CoreError::ConstraintViolation(format!(
                    "adjust_numeric on `{}.{}` violated min/max bounds",
                    schema.name, col.name
                )));
            }
            if let Some(max) = max_value
                && candidate > max.floor() as i64
            {
                return Err(CoreError::ConstraintViolation(format!(
                    "adjust_numeric on `{}.{}` violated min/max bounds",
                    schema.name, col.name
                )));
            }
            CellValue::Integer(candidate)
        }
        ColType::Number => {
            let cur = match existing.values.get(&col.name) {
                Some(CellValue::Number(n)) => *n,
                Some(CellValue::Integer(i)) => *i as f64,
                _ => 0.0,
            };
            let candidate = cur + delta;
            if let Some(min) = min_value
                && candidate < min
            {
                return Err(CoreError::ConstraintViolation(format!(
                    "adjust_numeric on `{}.{}` violated min/max bounds",
                    schema.name, col.name
                )));
            }
            if let Some(max) = max_value
                && candidate > max
            {
                return Err(CoreError::ConstraintViolation(format!(
                    "adjust_numeric on `{}.{}` violated min/max bounds",
                    schema.name, col.name
                )));
            }
            CellValue::Number(candidate)
        }
        _ => unreachable!(),
    };

    let mut next_values = existing.values.clone();
    next_values.insert(col.name, next_val);
    let next_ver = existing.row_version + 1;
    let now = Utc::now();
    let now_str = now.to_rfc3339();
    let values_json = serialize_row_values(schema, &next_values)?;

    sqlx::query(
        "UPDATE _tb_rows SET row_version = ?1, values_json = ?2, updated_at = ?3 WHERE table_id = ?4 AND id = ?5",
    )
    .bind(next_ver)
    .bind(&values_json)
    .bind(&now_str)
    .bind(schema.id)
    .bind(row_id)
    .execute(&mut **tx)
    .await?;

    let mut updated = RowData {
        id: row_id,
        parent_id: existing.parent_id,
        sort_order: existing.sort_order,
        row_version: next_ver,
        values: next_values,
        created_at: existing.created_at,
        updated_at: now,
    };
    updated.sync_system_timestamps(schema);

    record_audit_tx(tx, schema, "update", audit_ctx, Some(&existing), Some(&updated)).await?;
    Ok(updated)
}

async fn would_create_cycle_tx(
    tx: &mut Transaction<'_, Sqlite>,
    table_id: i64,
    row_id: RowId,
    target_pid: RowId,
) -> Result<bool> {
    if target_pid == row_id {
        return Ok(true);
    }
    let mut cur = Some(target_pid);
    let mut visited = HashSet::new();
    while let Some(id) = cur {
        if id == row_id {
            return Ok(true);
        }
        if !visited.insert(id) {
            break;
        }
        let parent: Option<Option<RowId>> =
            sqlx::query_scalar("SELECT parent_id FROM _tb_rows WHERE table_id = ?1 AND id = ?2")
                .bind(table_id)
                .bind(id)
                .fetch_optional(&mut **tx)
                .await?;
        cur = parent.flatten();
    }
    Ok(false)
}

async fn move_node_tx(
    tx: &mut Transaction<'_, Sqlite>,
    schema: &TableSchema,
    row_id: RowId,
    new_parent_id: Option<RowId>,
    new_sort_order: f64,
    sibling_rebalance: &[(RowId, f64)],
    audit_ctx: &AuditContext,
) -> Result<RowData> {
    let Some(existing) = fetch_row_conn(tx, schema, row_id).await? else {
        return Err(CoreError::ConstraintViolation(format!(
            "row {row_id} not found in `{}`",
            schema.name
        )));
    };

    if let Some(pid) = new_parent_id {
        if !row_exists_tx(tx, schema.id, pid).await? {
            return Err(CoreError::ConstraintViolation(format!(
                "target parent row {pid} does not exist in `{}`",
                schema.name
            )));
        }
        if would_create_cycle_tx(tx, schema.id, row_id, pid).await? {
            return Err(CoreError::CycleDetected {
                row_id,
                target_parent_id: pid,
            });
        }
    }

    let now = Utc::now();
    let now_str = now.to_rfc3339();

    for &(sib_id, sib_order) in sibling_rebalance {
        if sib_id == row_id {
            continue;
        }
        sqlx::query(
            "UPDATE _tb_rows SET sort_order = ?1, row_version = row_version + 1, updated_at = ?2 WHERE table_id = ?3 AND id = ?4",
        )
        .bind(sib_order)
        .bind(&now_str)
        .bind(schema.id)
        .bind(sib_id)
        .execute(&mut **tx)
        .await?;
    }

    let next_ver = existing.row_version + 1;
    sqlx::query(
        "UPDATE _tb_rows SET parent_id = ?1, sort_order = ?2, row_version = ?3, updated_at = ?4 WHERE table_id = ?5 AND id = ?6",
    )
    .bind(new_parent_id)
    .bind(new_sort_order)
    .bind(next_ver)
    .bind(&now_str)
    .bind(schema.id)
    .bind(row_id)
    .execute(&mut **tx)
    .await?;

    let mut updated = RowData {
        id: row_id,
        parent_id: new_parent_id,
        sort_order: new_sort_order,
        row_version: next_ver,
        values: existing.values.clone(),
        created_at: existing.created_at,
        updated_at: now,
    };
    updated.sync_system_timestamps(schema);

    record_audit_tx(tx, schema, "update", audit_ctx, Some(&existing), Some(&updated)).await?;
    Ok(updated)
}

async fn delete_row_tx(
    tx: &mut Transaction<'_, Sqlite>,
    schema: &TableSchema,
    row_id: RowId,
    policy: ChildDeletePolicy,
    audit_ctx: &AuditContext,
) -> Result<u64> {
    let Some(target) = fetch_row_conn(tx, schema, row_id).await? else {
        return Ok(0);
    };

    let direct_children: Vec<RowId> = sqlx::query_scalar(
        "SELECT id FROM _tb_rows WHERE table_id = ?1 AND parent_id = ?2 ORDER BY sort_order ASC, id ASC",
    )
    .bind(schema.id)
    .bind(row_id)
    .fetch_all(&mut **tx)
    .await?;

    match policy {
        ChildDeletePolicy::Reject => {
            if !direct_children.is_empty() {
                return Err(CoreError::HasChildren {
                    row_id,
                    child_count: direct_children.len(),
                });
            }
            sqlx::query("DELETE FROM _tb_rows WHERE table_id = ?1 AND id = ?2")
                .bind(schema.id)
                .bind(row_id)
                .execute(&mut **tx)
                .await?;
            record_audit_tx(tx, schema, "delete", audit_ctx, Some(&target), None).await?;
            Ok(1)
        }
        ChildDeletePolicy::Reparent => {
            let now = Utc::now();
            let now_str = now.to_rfc3339();
            for cid in direct_children {
                if let Some(before_child) = fetch_row_conn(tx, schema, cid).await? {
                    let next_ver = before_child.row_version + 1;
                    sqlx::query(
                        "UPDATE _tb_rows SET parent_id = ?1, row_version = ?2, updated_at = ?3 WHERE table_id = ?4 AND id = ?5",
                    )
                    .bind(target.parent_id)
                    .bind(next_ver)
                    .bind(&now_str)
                    .bind(schema.id)
                    .bind(cid)
                    .execute(&mut **tx)
                    .await?;
                    let mut after_child = before_child.clone();
                    after_child.parent_id = target.parent_id;
                    after_child.row_version = next_ver;
                    after_child.updated_at = now;
                    after_child.sync_system_timestamps(schema);
                    record_audit_tx(
                        tx,
                        schema,
                        "update",
                        audit_ctx,
                        Some(&before_child),
                        Some(&after_child),
                    )
                    .await?;
                }
            }
            sqlx::query("DELETE FROM _tb_rows WHERE table_id = ?1 AND id = ?2")
                .bind(schema.id)
                .bind(row_id)
                .execute(&mut **tx)
                .await?;
            record_audit_tx(tx, schema, "delete", audit_ctx, Some(&target), None).await?;
            Ok(1)
        }
        ChildDeletePolicy::Cascade => {
            // Collect entire subtree via BFS.
            let mut to_delete = Vec::new();
            let mut queue = VecDeque::new();
            let mut visited = HashSet::new();
            queue.push_back(row_id);
            visited.insert(row_id);
            while let Some(cur) = queue.pop_front() {
                to_delete.push(cur);
                let kids: Vec<RowId> = sqlx::query_scalar(
                    "SELECT id FROM _tb_rows WHERE table_id = ?1 AND parent_id = ?2",
                )
                .bind(schema.id)
                .bind(cur)
                .fetch_all(&mut **tx)
                .await?;
                for kid in kids {
                    if visited.insert(kid) {
                        queue.push_back(kid);
                    }
                }
            }

            let mut deleted_rows = Vec::with_capacity(to_delete.len());
            for &id in &to_delete {
                if let Some(r) = fetch_row_conn(tx, schema, id).await? {
                    deleted_rows.push(r);
                }
            }
            for &id in &to_delete {
                sqlx::query("DELETE FROM _tb_rows WHERE table_id = ?1 AND id = ?2")
                    .bind(schema.id)
                    .bind(id)
                    .execute(&mut **tx)
                    .await?;
            }
            for r in &deleted_rows {
                record_audit_tx(tx, schema, "delete", audit_ctx, Some(r), None).await?;
            }
            Ok(deleted_rows.len() as u64)
        }
    }
}

async fn restore_rows_tx(
    tx: &mut Transaction<'_, Sqlite>,
    schema: &TableSchema,
    rows: &[RowData],
    reparented_children: &[(RowId, Option<RowId>, Option<RowId>)],
    audit_ctx: &AuditContext,
) -> Result<Vec<RowData>> {
    let mut restored = Vec::with_capacity(rows.len());
    let mut max_id = 0i64;
    for row in rows {
        if row_exists_tx(tx, schema.id, row.id).await? {
            continue;
        }
        let mut cloned = row.clone();
        cloned.sync_system_timestamps(schema);
        let values_json = serialize_row_values(schema, &cloned.values)?;
        let created_str = cloned.created_at.to_rfc3339();
        let updated_str = cloned.updated_at.to_rfc3339();
        sqlx::query(
            r#"
            INSERT INTO _tb_rows
                (table_id, id, parent_id, sort_order, row_version, values_json, created_at, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            "#,
        )
        .bind(schema.id)
        .bind(cloned.id)
        .bind(cloned.parent_id)
        .bind(cloned.sort_order)
        .bind(cloned.row_version)
        .bind(&values_json)
        .bind(&created_str)
        .bind(&updated_str)
        .execute(&mut **tx)
        .await?;
        max_id = max_id.max(cloned.id);
        restored.push(cloned);
    }

    if max_id > 0 {
        bump_next_row_id_tx(tx, schema.id, max_id + 1).await?;
    }

    let now = Utc::now();
    let now_str = now.to_rfc3339();
    let mut reparent_audits = Vec::new();
    for &(child_id, old_parent_id, _) in reparented_children {
        if let Some(before) = fetch_row_conn(tx, schema, child_id).await? {
            let next_ver = before.row_version + 1;
            sqlx::query(
                "UPDATE _tb_rows SET parent_id = ?1, row_version = ?2, updated_at = ?3 WHERE table_id = ?4 AND id = ?5",
            )
            .bind(old_parent_id)
            .bind(next_ver)
            .bind(&now_str)
            .bind(schema.id)
            .bind(child_id)
            .execute(&mut **tx)
            .await?;
            let mut after = before.clone();
            after.parent_id = old_parent_id;
            after.row_version = next_ver;
            after.updated_at = now;
            after.sync_system_timestamps(schema);
            reparent_audits.push((before, after));
        }
    }

    for r in &restored {
        record_audit_tx(tx, schema, "insert", audit_ctx, None, Some(r)).await?;
    }
    for (b, a) in &reparent_audits {
        record_audit_tx(tx, schema, "update", audit_ctx, Some(b), Some(a)).await?;
    }
    Ok(restored)
}

async fn insert_seed_rows_tx(
    tx: &mut Transaction<'_, Sqlite>,
    schema: &TableSchema,
    specs: Vec<SeedRowSpec>,
    audit_ctx: &AuditContext,
) -> Result<()> {
    let mut key_to_id: HashMap<&'static str, RowId> = HashMap::new();
    for (idx, spec) in specs.into_iter().enumerate() {
        let parent_id = spec.parent_key.and_then(|pk| key_to_id.get(pk).copied());
        let row = create_row_tx(
            tx,
            schema,
            &spec.values,
            parent_id,
            ((idx + 1) as f64) * SORT_ORDER_STEP,
            audit_ctx,
            false,
        )
        .await?;
        key_to_id.insert(spec.local_key, row.id);
    }
    Ok(())
}

async fn record_audit_tx(
    tx: &mut Transaction<'_, Sqlite>,
    schema: &TableSchema,
    op: &str,
    ctx: &AuditContext,
    before: Option<&RowData>,
    after: Option<&RowData>,
) -> Result<()> {
    let effective_op = ctx
        .op_override
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(op);

    let before_map = before.map(|r| row_to_audit_map(schema, r));
    let after_map = after.map(|r| row_to_audit_map(schema, r));
    let (row_id, row_version, changed_fields) = match (&before_map, &after_map) {
        (None, Some(amap)) => {
            let row = after.expect("after row present");
            let mut changed: Vec<String> = amap
                .iter()
                .filter(|(k, v)| k.as_str() != "id" && k.as_str() != "sort_order" && !v.is_null())
                .map(|(k, _)| k.clone())
                .collect();
            changed.sort();
            (row.id, Some(row.row_version), changed)
        }
        (Some(_), None) => {
            let row = before.expect("before row present");
            (row.id, Some(row.row_version), Vec::new())
        }
        (Some(bmap), Some(amap)) => {
            let row = after.expect("after row present");
            let mut keys: HashSet<&String> = bmap.keys().collect();
            keys.extend(amap.keys());
            let mut changed: Vec<String> = keys
                .into_iter()
                .filter(|k| bmap.get(*k) != amap.get(*k))
                .cloned()
                .collect();
            changed.sort();
            if changed.is_empty() {
                return Ok(());
            }
            (row.id, Some(row.row_version), changed)
        }
        (None, None) => return Ok(()),
    };

    let before_json = before_map
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let after_json = after_map.as_ref().map(serde_json::to_string).transpose()?;
    let changed_json = serde_json::to_string(&changed_fields)?;
    let now_str = Utc::now().to_rfc3339();

    sqlx::query(
        r#"
        INSERT INTO _tb_row_audit_log
            (table_name, row_id, op, actor_source, actor_detail, batch_id, row_version,
             before_data_json, after_data_json, changed_fields_json, created_at)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
        "#,
    )
    .bind(&schema.name)
    .bind(row_id)
    .bind(effective_op)
    .bind(ctx.source.as_str())
    .bind(ctx.detail.as_deref().filter(|s| !s.is_empty()))
    .bind(ctx.batch_id.as_deref().filter(|s| !s.is_empty()))
    .bind(row_version)
    .bind(before_json)
    .bind(after_json)
    .bind(&changed_json)
    .bind(&now_str)
    .execute(&mut **tx)
    .await?;

    Ok(())
}

async fn load_views_conn(conn: &mut SqliteConnection, table_id: i64) -> Result<Vec<ViewDef>> {
    let rows = sqlx::query(
        "SELECT id, table_id, name, view_type, config_json, position FROM _tb_views WHERE table_id = ?1 ORDER BY position ASC, id ASC",
    )
    .bind(table_id)
    .fetch_all(&mut *conn)
    .await?;
    rows.iter().map(row_to_view_def).collect()
}

// ---------------------------------------------------------------------------
// Row & JSON Serialization Helpers
// ---------------------------------------------------------------------------

fn serialize_row_values(
    schema: &TableSchema,
    values: &BTreeMap<String, CellValue>,
) -> Result<String> {
    let mut map = serde_json::Map::new();
    for col in &schema.columns {
        if col.is_virtual() {
            continue;
        }
        if let Some(val) = values.get(&col.name)
            && !matches!(val, CellValue::Null)
        {
            map.insert(col.name.clone(), val.to_plain_json());
        }
    }
    Ok(serde_json::to_string(&map)?)
}

fn decode_row(schema: &TableSchema, row: &sqlx::sqlite::SqliteRow) -> Result<RowData> {
    let id: RowId = row.get("id");
    let parent_id: Option<RowId> = row.get("parent_id");
    let sort_order: f64 = row.get("sort_order");
    let row_version: i64 = row.get("row_version");
    let values_json: String = row.get("values_json");
    let created_str: String = row.get("created_at");
    let updated_str: String = row.get("updated_at");

    let created_at = parse_utc_timestamp(&created_str);
    let updated_at = parse_utc_timestamp(&updated_str);

    let raw_map: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&values_json).unwrap_or_default();

    let mut values = BTreeMap::new();
    for col in &schema.columns {
        if col.is_virtual() {
            continue;
        }
        if let Some(v) = raw_map.get(&col.name) {
            let cell = cell_from_stored_json(col, v);
            if !matches!(cell, CellValue::Null) {
                values.insert(col.name.clone(), cell);
            }
        }
    }

    let mut row_data = RowData {
        id,
        parent_id,
        sort_order,
        row_version,
        values,
        created_at,
        updated_at,
    };
    row_data.sync_system_timestamps(schema);
    Ok(row_data)
}

fn cell_from_stored_json(col: &ColumnSchema, val: &serde_json::Value) -> CellValue {
    if val.is_null() {
        return CellValue::Null;
    }
    match col.col_type {
        ColType::Text | ColType::Url | ColType::SingleSelect => val
            .as_str()
            .map(|s| CellValue::Text(s.to_string()))
            .unwrap_or(CellValue::Null),
        ColType::Integer | ColType::Reference => val
            .as_i64()
            .map(CellValue::Integer)
            .unwrap_or(CellValue::Null),
        ColType::Number => val
            .as_f64()
            .map(CellValue::Number)
            .unwrap_or(CellValue::Null),
        ColType::Boolean => val
            .as_bool()
            .map(CellValue::Boolean)
            .unwrap_or(CellValue::Null),
        ColType::Date => val
            .as_str()
            .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
            .map(CellValue::Date)
            .unwrap_or(CellValue::Null),
        ColType::MultiSelect => val
            .as_array()
            .map(|arr| {
                CellValue::MultiSelect(
                    arr.iter()
                        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                        .collect(),
                )
            })
            .unwrap_or(CellValue::Null),
        ColType::Attachment => CellValue::from_json_for_column(col, val).unwrap_or(CellValue::Null),
        ColType::Formula | ColType::CreatedAt | ColType::UpdatedAt => CellValue::Null,
    }
}

fn row_to_view_def(row: &sqlx::sqlite::SqliteRow) -> Result<ViewDef> {
    let vt_str: String = row.get("view_type");
    let cfg_str: String = row.get("config_json");
    let config: ViewConfig = serde_json::from_str(&cfg_str).unwrap_or_default();
    Ok(ViewDef {
        id: row.get("id"),
        table_id: row.get("table_id"),
        name: row.get("name"),
        view_type: ViewType::parse(&vt_str)?,
        config,
        position: row.get("position"),
    })
}

fn row_to_audit_entry(row: &sqlx::sqlite::SqliteRow) -> Result<RowAuditEntry> {
    let actor_str: String = row.get("actor_source");
    let before_json: Option<String> = row.get("before_data_json");
    let after_json: Option<String> = row.get("after_data_json");
    let changed_json: String = row.get("changed_fields_json");
    let created_str: String = row.get("created_at");

    let before_data = before_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?;
    let after_data = after_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?;
    let changed_fields: Vec<String> = serde_json::from_str(&changed_json).unwrap_or_default();

    Ok(RowAuditEntry {
        id: row.get("id"),
        table_name: row.get("table_name"),
        row_id: row.get("row_id"),
        op: row.get("op"),
        actor_source: ActorSource::parse(&actor_str),
        actor_detail: row.get("actor_detail"),
        batch_id: row.get("batch_id"),
        row_version: row.get("row_version"),
        before_data,
        after_data,
        changed_fields,
        created_at: parse_utc_timestamp(&created_str),
    })
}

fn parse_utc_timestamp(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn tighten_file_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
}
