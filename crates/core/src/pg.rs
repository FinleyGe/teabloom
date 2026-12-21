use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgRow};
use sqlx::{PgPool, Postgres, QueryBuilder, Row};

use crate::error::{CoreError, Result};
use crate::ident::{
    qualified_data_table, quote_ident, validate_column_name, validate_column_name_for_type,
    validate_ident, validate_table_name,
};
use crate::import_export::{
    ImportCommitPlan, ImportCommitResult, MAX_IMPORT_ROWS, MAX_PASTE_ROWS, PasteCommitPlan,
    PasteCommitResult, PasteUndoRedoResult,
};
use crate::model::{
    ActorSource, AuditContext, BatchOpResult, BatchRowOp, BatchWriteResult, CellValue,
    ChildDeletePolicy, ColId, ColType, ColumnOptions, ColumnSchema, ColumnUpdatePatch,
    MAX_BATCH_ROW_OPS, NewColumnDef, NewTableDef, PageLayout, RollbackResult, RowAuditEntry,
    RowData, RowId, TableSchema, TableSummary, ViewConfig, ViewDef, ViewType, WidgetLink,
    WidgetLinkKind, resolve_updated_column_options, validate_column_options,
};
use crate::seed::{
    SeedRowSpec, inventory_table_def, sample_inventory_rows, sample_suppliers_rows,
    sample_todos_rows, suppliers_table_def, todos_table_def,
};
use crate::tree::{SORT_ORDER_STEP, TableSnapshot};

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

#[derive(Debug, Clone)]
pub struct PgStore {
    pool: PgPool,
    database_url: String,
    default_audit: AuditContext,
}

impl PgStore {
    pub async fn connect(database_url: &str) -> Result<Self> {
        let connect_options = PgConnectOptions::from_str(database_url)?
            // Teabloom executes dynamic DDL (ALTER TABLE ... ADD/DROP/ALTER COLUMN) on
            // `teabloom_data.<table>` at runtime. Disabling sqlx's per-connection prepared
            // statement cache prevents PostgreSQL `0A000: cached plan must not change result type`
            // when a subsequent query reuses the same SQL text after a column type change.
            .statement_cache_capacity(0);
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .connect_with(connect_options)
            .await?;
        Ok(Self {
            pool,
            database_url: database_url.to_string(),
            default_audit: AuditContext::default(),
        })
    }

    pub fn with_audit_context(mut self, ctx: AuditContext) -> Self {
        self.default_audit = ctx;
        self
    }

    pub fn audit_context(&self) -> &AuditContext {
        &self.default_audit
    }

    async fn begin_audited_tx(
        &self,
        ctx: &AuditContext,
    ) -> Result<sqlx::Transaction<'_, Postgres>> {
        let mut tx = self.pool.begin().await?;
        apply_audit_context_in_tx(&mut tx, ctx).await?;
        Ok(tx)
    }

    async fn begin_audited_batch_tx(
        &self,
        base: &AuditContext,
    ) -> Result<(sqlx::Transaction<'_, Postgres>, String)> {
        let mut tx = self.pool.begin().await?;
        let batch_id = match &base.batch_id {
            Some(existing) if !existing.trim().is_empty() => existing.clone(),
            _ => sqlx::query_scalar::<_, String>("SELECT gen_random_uuid()::text")
                .fetch_one(&mut *tx)
                .await?,
        };
        let mut ctx = base.clone();
        ctx.batch_id = Some(batch_id.clone());
        apply_audit_context_in_tx(&mut tx, &ctx).await?;
        Ok((tx, batch_id))
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub fn database_url(&self) -> &str {
        &self.database_url
    }

    pub async fn run_migrations(&self) -> Result<()> {
        MIGRATOR.run(&self.pool).await?;
        Ok(())
    }

    /// Create a user table in `teabloom_data` and register its metadata in `teabloom_meta`
    /// atomically inside a single PostgreSQL transaction.
    pub async fn create_table(&self, def: &NewTableDef) -> Result<TableSchema> {
        validate_table_name(&def.name)?;
        if def.columns.is_empty() {
            return Err(CoreError::InvalidValue {
                column: "columns".to_string(),
                expected: "at least 1 column".to_string(),
                detail: "cannot create a table without columns".to_string(),
            });
        }
        for col in &def.columns {
            validate_column_name_for_type(&col.name, col.col_type)?;
            let effective_type = if col.is_formula || col.col_type == ColType::Formula {
                ColType::Formula
            } else {
                col.col_type
            };
            validate_column_options(&col.name, effective_type, &col.options)?;
        }

        let mut tx = self.pool.begin().await?;

        let table_id: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO teabloom_meta.tables (name, display_name, tree_enabled)
            VALUES ($1, $2, $3)
            RETURNING id
            "#,
        )
        .bind(&def.name)
        .bind(&def.display_name)
        .bind(def.tree_enabled)
        .fetch_one(&mut *tx)
        .await?;

        let mut primary_col_id: Option<ColId> = None;
        let mut columns = Vec::with_capacity(def.columns.len());

        for (pos, col) in def.columns.iter().enumerate() {
            let is_formula = col.is_formula || col.col_type == ColType::Formula;
            let options_json = serde_json::to_value(&col.options)?;
            let col_id: ColId = sqlx::query_scalar(
                r#"
                INSERT INTO teabloom_meta.columns
                    (table_id, name, display_name, col_type, is_formula, formula_expr, options_json, width_px, position)
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                RETURNING id
                "#,
            )
            .bind(table_id)
            .bind(&col.name)
            .bind(&col.display_name)
            .bind(col.col_type.as_str())
            .bind(is_formula)
            .bind(&col.formula_expr)
            .bind(options_json)
            .bind(col.width_px)
            .bind(pos as i32)
            .fetch_one(&mut *tx)
            .await?;

            if def.primary_column_name.as_deref() == Some(col.name.as_str()) {
                primary_col_id = Some(col_id);
            }

            columns.push(ColumnSchema {
                id: col_id,
                table_id,
                name: col.name.clone(),
                display_name: col.display_name.clone(),
                col_type: col.col_type,
                is_formula,
                formula_expr: col.formula_expr.clone(),
                formula_version: 1,
                options: col.options.clone(),
                width_px: col.width_px,
                position: pos as i32,
            });
        }

        if primary_col_id.is_none() {
            primary_col_id = columns.first().map(|c| c.id);
        }

        sqlx::query("UPDATE teabloom_meta.tables SET primary_col_id = $1 WHERE id = $2")
            .bind(primary_col_id)
            .bind(table_id)
            .execute(&mut *tx)
            .await?;

        let fq_table = qualified_data_table(&def.name)?;
        let mut ddl_cols = vec![
            "id BIGSERIAL PRIMARY KEY".to_string(),
            format!(
                "parent_id BIGINT REFERENCES {fq_table}(id) ON DELETE RESTRICT DEFERRABLE INITIALLY DEFERRED"
            ),
            "sort_order DOUBLE PRECISION NOT NULL DEFAULT 0".to_string(),
            "row_version BIGINT NOT NULL DEFAULT 1".to_string(),
            "created_at TIMESTAMPTZ NOT NULL DEFAULT now()".to_string(),
            "updated_at TIMESTAMPTZ NOT NULL DEFAULT now()".to_string(),
        ];

        for col in &def.columns {
            if col.is_formula || col.col_type.is_virtual() {
                continue;
            }
            let quoted = quote_ident(&col.name)?;
            ddl_cols.push(format!("{quoted} {}", col.col_type.pg_sql_type()));
        }

        let create_sql = format!("CREATE TABLE {fq_table} ({})", ddl_cols.join(", "));
        sqlx::query(&create_sql).execute(&mut *tx).await?;

        if def.tree_enabled {
            let idx_name = quote_ident(&format!("idx_{}_tree_order", def.name))?;
            let idx_sql = format!("CREATE INDEX {idx_name} ON {fq_table} (parent_id, sort_order)");
            sqlx::query(&idx_sql).execute(&mut *tx).await?;
        }

        let trg_sql = format!(
            "CREATE TRIGGER teabloom_notify_trg \
             AFTER INSERT OR UPDATE OR DELETE ON {fq_table} \
             FOR EACH ROW EXECUTE FUNCTION teabloom_meta.notify_row_change()"
        );
        sqlx::query(&trg_sql).execute(&mut *tx).await?;

        let audit_trg_sql = format!(
            "CREATE TRIGGER teabloom_row_audit_trg \
             AFTER INSERT OR UPDATE OR DELETE ON {fq_table} \
             FOR EACH ROW EXECUTE FUNCTION teabloom_meta.audit_row_change()"
        );
        sqlx::query(&audit_trg_sql).execute(&mut *tx).await?;

        let default_view_type = if def.tree_enabled {
            ViewType::TreeGrid.as_str()
        } else {
            ViewType::Grid.as_str()
        };
        sqlx::query(
            r#"
            INSERT INTO teabloom_meta.views (table_id, name, view_type, config_json, position)
            VALUES ($1, 'Default', $2, '{}'::jsonb, 0)
            ON CONFLICT (table_id, name) DO NOTHING
            "#,
        )
        .bind(table_id)
        .bind(default_view_type)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;

        Ok(TableSchema {
            id: table_id,
            name: def.name.clone(),
            display_name: def.display_name.clone(),
            tree_enabled: def.tree_enabled,
            primary_col_id,
            columns,
        })
    }

    pub async fn list_tables(&self) -> Result<Vec<TableSummary>> {
        let meta_rows = sqlx::query(
            r#"
            SELECT id, name, display_name, tree_enabled, primary_col_id
            FROM teabloom_meta.tables
            ORDER BY id ASC
            "#,
        )
        .fetch_all(&self.pool)
        .await?;

        if meta_rows.is_empty() {
            return Ok(Vec::new());
        }

        // Fetch row counts for all registered tables in a single SQL round-trip via UNION ALL
        // instead of N serial `SELECT COUNT(*)` queries.
        let mut union_parts = Vec::with_capacity(meta_rows.len());
        let mut names = Vec::with_capacity(meta_rows.len());
        for row in &meta_rows {
            let name: String = row.try_get("name")?;
            let fq_table = qualified_data_table(&name)?;
            // `qualified_data_table` enforces strict `[a-z][a-z0-9_]{0,62}` identifier validation.
            union_parts.push(format!(
                "SELECT '{name}'::TEXT AS table_name, COUNT(*)::BIGINT AS row_count FROM {fq_table}"
            ));
            names.push(name);
        }

        let counts_sql = union_parts.join(" UNION ALL ");
        let count_rows = sqlx::query(&counts_sql).fetch_all(&self.pool).await?;
        let mut counts_by_name = std::collections::HashMap::with_capacity(count_rows.len());
        for crow in count_rows {
            let tname: String = crow.try_get("table_name")?;
            let cnt: i64 = crow.try_get("row_count")?;
            counts_by_name.insert(tname, cnt);
        }

        let mut summaries = Vec::with_capacity(meta_rows.len());
        for (row, name) in meta_rows.into_iter().zip(names) {
            let row_count = counts_by_name.get(&name).copied().unwrap_or(0);
            summaries.push(TableSummary {
                id: row.try_get("id")?,
                name,
                display_name: row.try_get("display_name")?,
                tree_enabled: row.try_get("tree_enabled")?,
                primary_col_id: row.try_get("primary_col_id")?,
                row_count,
            });
        }
        Ok(summaries)
    }

    pub async fn load_table_schema(&self, table_name: &str) -> Result<TableSchema> {
        validate_table_name(table_name)?;

        let table_row = sqlx::query(
            r#"
            SELECT id, name, display_name, tree_enabled, primary_col_id
            FROM teabloom_meta.tables
            WHERE name = $1
            "#,
        )
        .bind(table_name)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;

        let table_id: i64 = table_row.try_get("id")?;
        let col_rows = sqlx::query(
            r#"
            SELECT id, table_id, name, display_name, col_type, is_formula,
                   formula_expr, formula_version, options_json, width_px, position
            FROM teabloom_meta.columns
            WHERE table_id = $1
            ORDER BY position ASC, id ASC
            "#,
        )
        .bind(table_id)
        .fetch_all(&self.pool)
        .await?;

        let mut columns = Vec::with_capacity(col_rows.len());
        for row in col_rows {
            let col_type_str: String = row.try_get("col_type")?;
            let options_val: serde_json::Value = row.try_get("options_json")?;
            let options: ColumnOptions = serde_json::from_value(options_val)?;
            columns.push(ColumnSchema {
                id: row.try_get("id")?,
                table_id: row.try_get("table_id")?,
                name: row.try_get("name")?,
                display_name: row.try_get("display_name")?,
                col_type: ColType::parse(&col_type_str)?,
                is_formula: row.try_get("is_formula")?,
                formula_expr: row.try_get("formula_expr")?,
                formula_version: row.try_get("formula_version")?,
                options,
                width_px: row.try_get("width_px")?,
                position: row.try_get("position")?,
            });
        }

        Ok(TableSchema {
            id: table_id,
            name: table_row.try_get("name")?,
            display_name: table_row.try_get("display_name")?,
            tree_enabled: table_row.try_get("tree_enabled")?,
            primary_col_id: table_row.try_get("primary_col_id")?,
            columns,
        })
    }

    pub async fn load_table_snapshot(&self, table_name: &str) -> Result<TableSnapshot> {
        let schema = self.load_table_schema(table_name).await?;
        let select_cols = build_select_list(&schema)?;
        let fq_table = qualified_data_table(&schema.name)?;
        let sql = format!("SELECT {select_cols} FROM {fq_table} ORDER BY sort_order ASC, id ASC");

        let pg_rows = sqlx::query(&sql).fetch_all(&self.pool).await?;
        let mut rows = Vec::with_capacity(pg_rows.len());
        for pg_row in &pg_rows {
            rows.push(decode_row(pg_row, &schema)?);
        }

        Ok(TableSnapshot::new(schema, rows))
    }

    pub async fn create_row(
        &self,
        schema: &TableSchema,
        values: &BTreeMap<String, CellValue>,
        parent_id: Option<RowId>,
        sort_order: f64,
    ) -> Result<RowData> {
        let mut tx = self.begin_audited_tx(&self.default_audit).await?;
        let row = create_row_in_tx(&mut tx, schema, values, parent_id, sort_order).await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Update one or more columns on a row using strict `row_version` optimistic locking.
    pub async fn update_row(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        patch: &BTreeMap<String, CellValue>,
        expected_row_version: i64,
    ) -> Result<RowData> {
        if patch.is_empty() {
            return self
                .fetch_row_by_id(schema, row_id)
                .await?
                .ok_or_else(|| CoreError::ConstraintViolation(format!("row {row_id} not found")));
        }

        let mut tx = self.begin_audited_tx(&self.default_audit).await?;
        let row = update_row_in_tx(&mut tx, schema, row_id, patch, expected_row_version).await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Atomically adjust a numeric column (`col = COALESCE(col, 0) + delta`) with optional bounds.
    pub async fn adjust_numeric(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        column_name: &str,
        delta: f64,
        min_value: Option<f64>,
        max_value: Option<f64>,
    ) -> Result<RowData> {
        let mut tx = self.begin_audited_tx(&self.default_audit).await?;
        let row = adjust_numeric_in_tx(
            &mut tx,
            schema,
            row_id,
            column_name,
            delta,
            min_value,
            max_value,
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Move a tree node to a new parent and/or sort order with an in-transaction recursive CTE
    /// cycle check.
    pub async fn move_node(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        new_sort_order: f64,
    ) -> Result<RowData> {
        self.move_node_with_rebalance(schema, row_id, new_parent_id, new_sort_order, &[])
            .await
    }

    /// Move a tree node with optional sibling `sort_order` rebalance updates inside the same
    /// atomic PostgreSQL transaction.
    pub async fn move_node_with_rebalance(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        new_sort_order: f64,
        sibling_rebalance: &[(RowId, f64)],
    ) -> Result<RowData> {
        let mut tx = if sibling_rebalance.is_empty() {
            self.begin_audited_tx(&self.default_audit).await?
        } else {
            self.begin_audited_batch_tx(&self.default_audit).await?.0
        };
        let row = move_node_in_tx(
            &mut tx,
            schema,
            row_id,
            new_parent_id,
            new_sort_order,
            sibling_rebalance,
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Delete a row using an explicit policy for its children (`reject`, `reparent`, `cascade`).
    pub async fn delete_row(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        policy: ChildDeletePolicy,
    ) -> Result<u64> {
        let mut tx = match policy {
            ChildDeletePolicy::Reject => self.begin_audited_tx(&self.default_audit).await?,
            ChildDeletePolicy::Reparent | ChildDeletePolicy::Cascade => {
                self.begin_audited_batch_tx(&self.default_audit).await?.0
            }
        };
        let deleted = delete_row_in_tx(&mut tx, schema, row_id, policy).await?;
        tx.commit().await?;
        Ok(deleted)
    }

    pub async fn fetch_row_by_id(
        &self,
        schema: &TableSchema,
        row_id: RowId,
    ) -> Result<Option<RowData>> {
        let fq_table = qualified_data_table(&schema.name)?;
        let select_cols = build_select_list(schema)?;
        let sql = format!("SELECT {select_cols} FROM {fq_table} WHERE id = $1");
        let row = sqlx::query(&sql)
            .bind(row_id)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(r) => Ok(Some(decode_row(&r, schema)?)),
            None => Ok(None),
        }
    }

    /// Batch-fetch multiple rows in one round-trip (`WHERE id = ANY($1)`) for LISTEN/NOTIFY patch sync.
    pub async fn fetch_rows_by_ids(
        &self,
        schema: &TableSchema,
        row_ids: &[RowId],
    ) -> Result<Vec<RowData>> {
        if row_ids.is_empty() {
            return Ok(Vec::new());
        }
        let fq_table = qualified_data_table(&schema.name)?;
        let select_cols = build_select_list(schema)?;
        let sql = format!("SELECT {select_cols} FROM {fq_table} WHERE id = ANY($1)");
        let pg_rows = sqlx::query(&sql)
            .bind(row_ids)
            .fetch_all(&self.pool)
            .await?;
        let mut out = Vec::with_capacity(pg_rows.len());
        for r in &pg_rows {
            out.push(decode_row(r, schema)?);
        }
        Ok(out)
    }

    /// Recursive CTE query returning `(row_id, depth)` for a subtree (or full forest when `root_id` is None).
    pub async fn query_subtree_ids(
        &self,
        table_name: &str,
        root_id: Option<RowId>,
        max_depth: Option<u32>,
    ) -> Result<Vec<(RowId, u32)>> {
        let fq_table = qualified_data_table(table_name)?;
        let max_d = max_depth.map(|d| d as i32);

        let rows = if let Some(rid) = root_id {
            let sql = format!(
                r#"
                WITH RECURSIVE tree AS (
                    SELECT id, parent_id, sort_order, 0::INT AS depth, ARRAY[id] AS path
                    FROM {fq_table}
                    WHERE id = $1
                    UNION ALL
                    SELECT c.id, c.parent_id, c.sort_order, t.depth + 1, t.path || c.id
                    FROM {fq_table} c
                    JOIN tree t ON c.parent_id = t.id
                    WHERE NOT (c.id = ANY(t.path))
                      AND ($2::INT IS NULL OR t.depth < $2)
                )
                SELECT id, depth FROM tree ORDER BY depth ASC, sort_order ASC, id ASC
                "#
            );
            sqlx::query(&sql)
                .bind(rid)
                .bind(max_d)
                .fetch_all(&self.pool)
                .await?
        } else {
            let sql = format!(
                r#"
                WITH RECURSIVE tree AS (
                    SELECT id, parent_id, sort_order, 0::INT AS depth, ARRAY[id] AS path
                    FROM {fq_table}
                    WHERE parent_id IS NULL
                    UNION ALL
                    SELECT c.id, c.parent_id, c.sort_order, t.depth + 1, t.path || c.id
                    FROM {fq_table} c
                    JOIN tree t ON c.parent_id = t.id
                    WHERE NOT (c.id = ANY(t.path))
                      AND ($1::INT IS NULL OR t.depth < $1)
                )
                SELECT id, depth FROM tree ORDER BY depth ASC, sort_order ASC, id ASC
                "#
            );
            sqlx::query(&sql)
                .bind(max_d)
                .fetch_all(&self.pool)
                .await?
        };

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let id: i64 = r.try_get("id")?;
            let depth: i32 = r.try_get("depth")?;
            out.push((id, depth.max(0) as u32));
        }
        Ok(out)
    }

    /// Create or update a formula column in `teabloom_meta.columns`, incrementing `formula_version`.
    /// Callers should validate syntax, DAG acyclicity, and dry-run via `FormulaEngine` first.
    pub async fn upsert_formula_column(
        &self,
        table_name: &str,
        col_name: &str,
        display_name: &str,
        formula_expr: &str,
        unit: Option<String>,
    ) -> Result<ColumnSchema> {
        validate_table_name(table_name)?;
        validate_column_name(col_name)?;

        let mut tx = self.pool.begin().await?;
        let table_id: i64 =
            sqlx::query_scalar("SELECT id FROM teabloom_meta.tables WHERE name = $1")
                .bind(table_name)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;

        let existing = sqlx::query(
            r#"
            SELECT id, is_formula, options_json, width_px, position, formula_version
            FROM teabloom_meta.columns
            WHERE table_id = $1 AND name = $2
            "#,
        )
        .bind(table_id)
        .bind(col_name)
        .fetch_optional(&mut *tx)
        .await?;

        let col_schema = if let Some(row) = existing {
            let is_formula: bool = row.try_get("is_formula")?;
            if !is_formula {
                return Err(CoreError::ConstraintViolation(format!(
                    "column `{col_name}` in table `{table_name}` is a physical column and cannot be overwritten with a formula"
                )));
            }
            let id: ColId = row.try_get("id")?;
            let width_px: f32 = row.try_get("width_px")?;
            let position: i32 = row.try_get("position")?;
            let prev_opts_val: serde_json::Value = row.try_get("options_json")?;
            let mut opts: ColumnOptions = serde_json::from_value(prev_opts_val)?;
            if unit.is_some() {
                opts.unit = unit;
            }
            let opts_json = serde_json::to_value(&opts)?;

            let next_ver: i32 = sqlx::query_scalar(
                r#"
                UPDATE teabloom_meta.columns
                SET display_name = $1,
                    formula_expr = $2,
                    formula_version = formula_version + 1,
                    options_json = $3
                WHERE id = $4
                RETURNING formula_version
                "#,
            )
            .bind(display_name)
            .bind(formula_expr)
            .bind(opts_json)
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;

            ColumnSchema {
                id,
                table_id,
                name: col_name.to_string(),
                display_name: display_name.to_string(),
                col_type: ColType::Formula,
                is_formula: true,
                formula_expr: Some(formula_expr.to_string()),
                formula_version: next_ver,
                options: opts,
                width_px,
                position,
            }
        } else {
            let max_pos: i32 = sqlx::query_scalar(
                "SELECT COALESCE(MAX(position), -1) FROM teabloom_meta.columns WHERE table_id = $1",
            )
            .bind(table_id)
            .fetch_one(&mut *tx)
            .await?;
            let next_pos = max_pos + 1;
            let opts = ColumnOptions {
                unit,
                ..Default::default()
            };
            let opts_json = serde_json::to_value(&opts)?;
            let id: ColId = sqlx::query_scalar(
                r#"
                INSERT INTO teabloom_meta.columns
                    (table_id, name, display_name, col_type, is_formula, formula_expr, formula_version, options_json, width_px, position)
                VALUES ($1, $2, $3, 'formula', TRUE, $4, 1, $5, 120.0, $6)
                RETURNING id
                "#,
            )
            .bind(table_id)
            .bind(col_name)
            .bind(display_name)
            .bind(formula_expr)
            .bind(opts_json)
            .bind(next_pos)
            .fetch_one(&mut *tx)
            .await?;

            ColumnSchema {
                id,
                table_id,
                name: col_name.to_string(),
                display_name: display_name.to_string(),
                col_type: ColType::Formula,
                is_formula: true,
                formula_expr: Some(formula_expr.to_string()),
                formula_version: 1,
                options: opts,
                width_px: 120.0,
                position: next_pos,
            }
        };

        tx.commit().await?;
        Ok(col_schema)
    }

    pub async fn delete_formula_column(&self, table_name: &str, col_name: &str) -> Result<bool> {
        validate_table_name(table_name)?;
        validate_column_name(col_name)?;
        let affected = sqlx::query(
            r#"
            DELETE FROM teabloom_meta.columns c
            USING teabloom_meta.tables t
            WHERE c.table_id = t.id AND t.name = $1 AND c.name = $2 AND c.is_formula = TRUE
            "#,
        )
        .bind(table_name)
        .bind(col_name)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }

    /// Add a physical column to an existing user table atomically across `teabloom_data` and
    /// `teabloom_meta.columns`.
    pub async fn add_column(&self, table_name: &str, def: &NewColumnDef) -> Result<ColumnSchema> {
        validate_table_name(table_name)?;
        validate_column_name_for_type(&def.name, def.col_type)?;

        if def.is_formula || def.col_type == ColType::Formula {
            return Err(CoreError::InvalidValue {
                column: def.name.clone(),
                expected: "physical column type".to_string(),
                detail: "use upsert_formula_column to add or update formula columns".to_string(),
            });
        }
        validate_column_options(&def.name, def.col_type, &def.options)?;

        let mut tx = self.pool.begin().await?;

        let table_id: i64 = sqlx::query_scalar("SELECT id FROM teabloom_meta.tables WHERE name = $1")
            .bind(table_name)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;

        if def.col_type == ColType::Reference {
            let ref_table = def
                .options
                .ref_table
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| CoreError::InvalidValue {
                    column: def.name.clone(),
                    expected: "options.ref_table".to_string(),
                    detail: "reference columns require a target table name".to_string(),
                })?;
            validate_table_name(ref_table)?;
            let exists: Option<i64> =
                sqlx::query_scalar("SELECT id FROM teabloom_meta.tables WHERE name = $1")
                    .bind(ref_table)
                    .fetch_optional(&mut *tx)
                    .await?;
            if exists.is_none() {
                return Err(CoreError::UnknownTable(ref_table.to_string()));
            }
        }

        let dup: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM teabloom_meta.columns WHERE table_id = $1 AND name = $2",
        )
        .bind(table_id)
        .bind(&def.name)
        .fetch_optional(&mut *tx)
        .await?;
        if dup.is_some() {
            return Err(CoreError::ConstraintViolation(format!(
                "column `{}` already exists in table `{table_name}`",
                def.name
            )));
        }

        let next_pos: i32 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM teabloom_meta.columns WHERE table_id = $1",
        )
        .bind(table_id)
        .fetch_one(&mut *tx)
        .await?;

        if !def.col_type.is_virtual() {
            let fq_table = qualified_data_table(table_name)?;
            let qcol = quote_ident(&def.name)?;
            let alter_sql = format!(
                "ALTER TABLE {fq_table} ADD COLUMN {qcol} {}",
                def.col_type.pg_sql_type()
            );
            sqlx::query(&alter_sql).execute(&mut *tx).await?;
        }

        let display_name = if def.display_name.trim().is_empty() {
            def.name.clone()
        } else {
            def.display_name.trim().to_string()
        };
        let width_px = if def.width_px > 0.0 {
            def.width_px
        } else {
            160.0
        };
        let options_json = serde_json::to_value(&def.options)?;

        let col_id: ColId = sqlx::query_scalar(
            r#"
            INSERT INTO teabloom_meta.columns
                (table_id, name, display_name, col_type, is_formula, formula_expr, options_json, width_px, position)
            VALUES ($1, $2, $3, $4, FALSE, NULL, $5, $6, $7)
            RETURNING id
            "#,
        )
        .bind(table_id)
        .bind(&def.name)
        .bind(&display_name)
        .bind(def.col_type.as_str())
        .bind(options_json)
        .bind(width_px)
        .bind(next_pos)
        .fetch_one(&mut *tx)
        .await?;

        sqlx::query("UPDATE teabloom_meta.tables SET updated_at = now() WHERE id = $1")
            .bind(table_id)
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;

        Ok(ColumnSchema {
            id: col_id,
            table_id,
            name: def.name.clone(),
            display_name,
            col_type: def.col_type,
            is_formula: false,
            formula_expr: None,
            formula_version: 1,
            options: def.options.clone(),
            width_px,
            position: next_pos,
        })
    }

    /// Drop a physical or formula column atomically across `teabloom_data` and `teabloom_meta`.
    /// Refuses to drop the last remaining column in a table, and automatically promotes a new
    /// `primary_col_id` if the primary column was dropped.
    pub async fn drop_column(&self, table_name: &str, col_name: &str) -> Result<()> {
        validate_table_name(table_name)?;
        validate_ident(col_name)?;

        let mut tx = self.pool.begin().await?;

        let tbl_row = sqlx::query(
            "SELECT id, primary_col_id FROM teabloom_meta.tables WHERE name = $1 FOR UPDATE",
        )
        .bind(table_name)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;

        let table_id: i64 = tbl_row.try_get("id")?;
        let primary_col_id: Option<ColId> = tbl_row.try_get("primary_col_id")?;

        let cols = sqlx::query(
            r#"
            SELECT id, name, col_type, is_formula
            FROM teabloom_meta.columns
            WHERE table_id = $1
            ORDER BY position ASC, id ASC
            "#,
        )
        .bind(table_id)
        .fetch_all(&mut *tx)
        .await?;

        let mut target: Option<(ColId, bool)> = None;
        let mut remaining: Vec<(ColId, bool)> = Vec::with_capacity(cols.len());
        for row in &cols {
            let cid: ColId = row.try_get("id")?;
            let cname: String = row.try_get("name")?;
            let ctype_str: String = row.try_get("col_type")?;
            let ctype = ColType::parse(&ctype_str)?;
            let is_formula: bool = row.try_get("is_formula")?;
            let is_virtual = is_formula || ctype.is_virtual();
            if cname == col_name {
                target = Some((cid, is_virtual));
            } else {
                remaining.push((cid, is_virtual));
            }
        }

        let Some((col_id, is_virtual)) = target else {
            return Err(CoreError::UnknownColumn {
                table: table_name.to_string(),
                column: col_name.to_string(),
            });
        };

        if remaining.is_empty() {
            return Err(CoreError::ConstraintViolation(format!(
                "cannot drop the last remaining column `{col_name}` in table `{table_name}`"
            )));
        }

        if !is_virtual {
            let fq_table = qualified_data_table(table_name)?;
            let qcol = quote_ident(col_name)?;
            let alter_sql = format!("ALTER TABLE {fq_table} DROP COLUMN IF EXISTS {qcol}");
            sqlx::query(&alter_sql).execute(&mut *tx).await?;
        }

        sqlx::query("DELETE FROM teabloom_meta.columns WHERE id = $1")
            .bind(col_id)
            .execute(&mut *tx)
            .await?;

        // Clean up dangling references to the dropped column in all persisted views for this table.
        let view_rows = sqlx::query(
            "SELECT id, config_json FROM teabloom_meta.views WHERE table_id = $1 FOR UPDATE",
        )
        .bind(table_id)
        .fetch_all(&mut *tx)
        .await?;
        for vrow in view_rows {
            let view_id: i64 = vrow.try_get("id")?;
            let config_json: serde_json::Value = vrow.try_get("config_json")?;
            if let Ok(mut cfg) = serde_json::from_value::<ViewConfig>(config_json)
                && cfg.prune_dropped_column(col_name)
            {
                let updated_json = serde_json::to_value(&cfg)?;
                sqlx::query(
                    "UPDATE teabloom_meta.views SET config_json = $1, updated_at = now() WHERE id = $2",
                )
                .bind(updated_json)
                .bind(view_id)
                .execute(&mut *tx)
                .await?;
            }
        }

        if primary_col_id == Some(col_id) {
            let next_primary = remaining
                .iter()
                .find(|(_, f)| !*f)
                .or_else(|| remaining.first())
                .map(|(id, _)| *id);
            sqlx::query(
                "UPDATE teabloom_meta.tables SET primary_col_id = $1, updated_at = now() WHERE id = $2",
            )
            .bind(next_primary)
            .bind(table_id)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query("UPDATE teabloom_meta.tables SET updated_at = now() WHERE id = $1")
                .bind(table_id)
                .execute(&mut *tx)
                .await?;
        }

        tx.commit().await?;
        Ok(())
    }

    /// Drop a user table atomically from `teabloom_data` and `teabloom_meta`.
    pub async fn drop_table(&self, table_name: &str) -> Result<()> {
        validate_table_name(table_name)?;
        let mut tx = self.pool.begin().await?;

        let table_id: i64 = sqlx::query_scalar("SELECT id FROM teabloom_meta.tables WHERE name = $1")
            .bind(table_name)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;

        let fq_table = qualified_data_table(table_name)?;
        let drop_sql = format!("DROP TABLE IF EXISTS {fq_table}");
        sqlx::query(&drop_sql).execute(&mut *tx).await?;

        sqlx::query("DELETE FROM teabloom_meta.row_audit_log WHERE table_name = $1")
            .bind(table_name)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM teabloom_meta.tables WHERE id = $1")
            .bind(table_id)
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;
        Ok(())
    }

    /// Update a table's display name and tree_enabled flag in `teabloom_meta.tables`.
    pub async fn update_table_meta(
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
        let res = sqlx::query(
            r#"
            UPDATE teabloom_meta.tables
            SET display_name = $1, tree_enabled = $2, updated_at = now()
            WHERE name = $3
            "#,
        )
        .bind(trimmed)
        .bind(tree_enabled)
        .bind(table_name)
        .execute(&self.pool)
        .await?;
        if res.rows_affected() == 0 {
            return Err(CoreError::UnknownTable(table_name.to_string()));
        }
        Ok(())
    }

    /// Update a column's metadata and/or physical SQL type in place inside a single transaction.
    pub async fn update_column(
        &self,
        table_name: &str,
        col_name: &str,
        patch: &ColumnUpdatePatch,
    ) -> Result<ColumnSchema> {
        validate_table_name(table_name)?;
        validate_ident(col_name)?;

        let mut tx = self.pool.begin().await?;
        let table_id: i64 =
            sqlx::query_scalar("SELECT id FROM teabloom_meta.tables WHERE name = $1")
                .bind(table_name)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;

        let row = sqlx::query(
            r#"
            SELECT id, display_name, col_type, is_formula, formula_expr, formula_version,
                   options_json, width_px, position
            FROM teabloom_meta.columns
            WHERE table_id = $1 AND name = $2
            "#,
        )
        .bind(table_id)
        .bind(col_name)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| CoreError::UnknownColumn {
            table: table_name.to_string(),
            column: col_name.to_string(),
        })?;

        let col_id: ColId = row.try_get("id")?;
        let cur_display: String = row.try_get("display_name")?;
        let cur_type_str: String = row.try_get("col_type")?;
        let cur_type = ColType::parse(&cur_type_str)?;
        let is_formula: bool = row.try_get("is_formula")?;
        let formula_expr: Option<String> = row.try_get("formula_expr")?;
        let formula_version: i32 = row.try_get("formula_version")?;
        let cur_opts_val: serde_json::Value = row.try_get("options_json")?;
        let cur_opts: ColumnOptions = serde_json::from_value(cur_opts_val)?;
        let cur_width: f32 = row.try_get("width_px")?;
        let position: i32 = row.try_get("position")?;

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
            None => cur_display,
        };

        let next_type = patch.col_type.unwrap_or(cur_type);
        let next_opts = resolve_updated_column_options(
            col_name,
            &cur_opts,
            next_type,
            patch.options.as_ref(),
        )?;
        if next_type != cur_type {
            if is_formula || cur_type.is_virtual() || next_type.is_virtual() {
                return Err(CoreError::ConstraintViolation(
                    "cannot convert between physical, formula, and system timestamp column types"
                        .to_string(),
                ));
            }
            if cur_type == ColType::Attachment && next_type != ColType::Text {
                return Err(CoreError::ConstraintViolation(
                    "attachment columns can only be converted to text (filename list)".to_string(),
                ));
            }
            if cur_type != ColType::Attachment && next_type == ColType::Attachment {
                return Err(CoreError::ConstraintViolation(
                    "cannot convert an existing column into an attachment column".to_string(),
                ));
            }
            let old_sql = cur_type.pg_sql_type();
            let new_sql = next_type.pg_sql_type();
            if old_sql != new_sql {
                let fq_table = qualified_data_table(table_name)?;
                let qcol = quote_ident(col_name)?;
                let using_expr = build_column_type_using_expr(cur_type, next_type, &qcol);
                let alter_sql = format!(
                    "ALTER TABLE {fq_table} ALTER COLUMN {qcol} TYPE {new_sql} USING {using_expr}"
                );
                sqlx::query(&alter_sql).execute(&mut *tx).await?;
            }
        }

        let next_width = patch.width_px.unwrap_or(cur_width).clamp(60.0, 1200.0);
        let opts_json = serde_json::to_value(&next_opts)?;

        sqlx::query(
            r#"
            UPDATE teabloom_meta.columns
            SET display_name = $1,
                col_type = $2,
                options_json = $3,
                width_px = $4
            WHERE id = $5
            "#,
        )
        .bind(&next_display)
        .bind(next_type.as_str())
        .bind(opts_json)
        .bind(next_width)
        .bind(col_id)
        .execute(&mut *tx)
        .await?;

        sqlx::query("UPDATE teabloom_meta.tables SET updated_at = now() WHERE id = $1")
            .bind(table_id)
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;

        Ok(ColumnSchema {
            id: col_id,
            table_id,
            name: col_name.to_string(),
            display_name: next_display,
            col_type: next_type,
            is_formula,
            formula_expr,
            formula_version,
            options: next_opts,
            width_px: next_width,
            position,
        })
    }

    /// Restore previously deleted rows (preserving original `id`s and reparented children)
    /// atomically inside a single transaction, and advance the table's `id` sequence.
    pub async fn restore_rows(
        &self,
        schema: &TableSchema,
        rows: &[RowData],
        reparented_children: &[(RowId, Option<RowId>, Option<RowId>)],
    ) -> Result<Vec<RowData>> {
        let fq_table = qualified_data_table(&schema.name)?;
        let select_cols = build_select_list(schema)?;
        let (mut tx, _) = self.begin_audited_batch_tx(&self.default_audit).await?;
        let mut restored = Vec::with_capacity(rows.len());

        for row in rows {
            let mut col_names = vec![
                "id".to_string(),
                "parent_id".to_string(),
                "sort_order".to_string(),
            ];
            let mut bound_cols: Vec<(&ColumnSchema, CellValue)> = Vec::new();
            for col in &schema.columns {
                if col.is_virtual() {
                    continue;
                }
                if let Some(val) = row.values.get(&col.name) {
                    col_names.push(quote_ident(&col.name)?);
                    bound_cols.push((col, val.clone()));
                }
            }

            let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new(format!(
                "INSERT INTO {fq_table} ({}) VALUES (",
                col_names.join(", ")
            ));
            qb.push_bind(row.id);
            qb.push(", ");
            qb.push_bind(row.parent_id);
            qb.push(", ");
            qb.push_bind(row.sort_order);
            for (col, val) in bound_cols {
                qb.push(", ");
                push_cell_bind(&mut qb, col, val)?;
            }
            qb.push(format!(
                ") ON CONFLICT (id) DO NOTHING RETURNING {select_cols}"
            ));

            if let Some(pg_row) = qb.build().fetch_optional(&mut *tx).await? {
                restored.push(decode_row(&pg_row, schema)?);
            }
        }

        for &(child_id, old_parent_id, _) in reparented_children {
            let reparent_sql = format!(
                "UPDATE {fq_table} \
                 SET parent_id = $1, row_version = row_version + 1, updated_at = now() \
                 WHERE id = $2"
            );
            sqlx::query(&reparent_sql)
                .bind(old_parent_id)
                .bind(child_id)
                .execute(&mut *tx)
                .await?;
        }

        let seq_sql = format!(
            "SELECT setval(pg_get_serial_sequence($1, 'id'), \
             COALESCE((SELECT MAX(id) FROM {fq_table}), 1), true)"
        );
        let _ = sqlx::query_scalar::<_, Option<i64>>(&seq_sql)
            .bind(&fq_table)
            .fetch_one(&mut *tx)
            .await?;

        tx.commit().await?;
        Ok(restored)
    }

    /// List all saved views for `table_name`, lazily creating a default view if none exist yet.
    pub async fn list_views(&self, table_name: &str) -> Result<Vec<ViewDef>> {
        validate_table_name(table_name)?;
        let tbl_row = sqlx::query(
            "SELECT id, tree_enabled FROM teabloom_meta.tables WHERE name = $1",
        )
        .bind(table_name)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;
        let table_id: i64 = tbl_row.try_get("id")?;
        let tree_enabled: bool = tbl_row.try_get("tree_enabled")?;

        let rows = sqlx::query(
            r#"
            SELECT id, table_id, name, view_type, config_json, position
            FROM teabloom_meta.views
            WHERE table_id = $1
            ORDER BY position ASC, id ASC
            "#,
        )
        .bind(table_id)
        .fetch_all(&self.pool)
        .await?;

        if rows.is_empty() {
            let default_ty = if tree_enabled {
                ViewType::TreeGrid.as_str()
            } else {
                ViewType::Grid.as_str()
            };
            let _ = sqlx::query(
                r#"
                INSERT INTO teabloom_meta.views (table_id, name, view_type, config_json, position)
                VALUES ($1, 'Default', $2, '{}'::jsonb, 0)
                ON CONFLICT (table_id, name) DO NOTHING
                "#,
            )
            .bind(table_id)
            .bind(default_ty)
            .execute(&self.pool)
            .await?;

            let seeded_rows = sqlx::query(
                r#"
                SELECT id, table_id, name, view_type, config_json, position
                FROM teabloom_meta.views
                WHERE table_id = $1
                ORDER BY position ASC, id ASC
                "#,
            )
            .bind(table_id)
            .fetch_all(&self.pool)
            .await?;
            return seeded_rows.iter().map(decode_view_row).collect();
        }

        rows.iter().map(decode_view_row).collect()
    }

    pub async fn get_view(&self, view_id: i64) -> Result<ViewDef> {
        let row = sqlx::query(
            r#"
            SELECT id, table_id, name, view_type, config_json, position
            FROM teabloom_meta.views
            WHERE id = $1
            "#,
        )
        .bind(view_id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| CoreError::ConstraintViolation(format!("view {view_id} not found")))?;
        decode_view_row(&row)
    }

    pub async fn create_view(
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
        let mut tx = self.pool.begin().await?;
        let table_id: i64 =
            sqlx::query_scalar("SELECT id FROM teabloom_meta.tables WHERE name = $1")
                .bind(table_name)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;

        let max_pos: i32 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(position), -1) FROM teabloom_meta.views WHERE table_id = $1",
        )
        .bind(table_id)
        .fetch_one(&mut *tx)
        .await?;
        let config_json = serde_json::to_value(config)?;

        let pg_row = sqlx::query(
            r#"
            INSERT INTO teabloom_meta.views (table_id, name, view_type, config_json, position)
            VALUES ($1, $2, $3, $4, $5)
            RETURNING id, table_id, name, view_type, config_json, position
            "#,
        )
        .bind(table_id)
        .bind(trimmed)
        .bind(view_type.as_str())
        .bind(config_json)
        .bind(max_pos + 1)
        .fetch_one(&mut *tx)
        .await?;

        tx.commit().await?;
        decode_view_row(&pg_row)
    }

    pub async fn update_view(
        &self,
        view_id: i64,
        name: Option<&str>,
        view_type: Option<ViewType>,
        config: Option<&ViewConfig>,
    ) -> Result<ViewDef> {
        let mut tx = self.pool.begin().await?;
        let existing_row = sqlx::query(
            r#"
            SELECT id, table_id, name, view_type, config_json, position
            FROM teabloom_meta.views
            WHERE id = $1
            "#,
        )
        .bind(view_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| CoreError::ConstraintViolation(format!("view {view_id} not found")))?;

        let existing = decode_view_row(&existing_row)?;
        let next_name = match name {
            Some(n) => {
                let t = n.trim();
                if t.is_empty() {
                    return Err(CoreError::InvalidValue {
                        column: "name".to_string(),
                        expected: "non-empty string".to_string(),
                        detail: "view name cannot be empty".to_string(),
                    });
                }
                t.to_string()
            }
            None => existing.name,
        };
        let next_type = view_type.unwrap_or(existing.view_type);
        let next_config = match config {
            Some(incoming) => {
                let mut merged = incoming.clone();
                // Preserve unknown top-level keys (e.g. `kanban`) from the persisted config
                // when the caller did not explicitly overwrite them.
                for (k, v) in existing.config.extra {
                    merged.extra.entry(k).or_insert(v);
                }
                merged
            }
            None => existing.config,
        };
        let config_json = serde_json::to_value(&next_config)?;

        let updated = sqlx::query(
            r#"
            UPDATE teabloom_meta.views
            SET name = $1, view_type = $2, config_json = $3, updated_at = now()
            WHERE id = $4
            RETURNING id, table_id, name, view_type, config_json, position
            "#,
        )
        .bind(&next_name)
        .bind(next_type.as_str())
        .bind(config_json)
        .bind(view_id)
        .fetch_one(&mut *tx)
        .await?;

        tx.commit().await?;
        decode_view_row(&updated)
    }

    pub async fn delete_view(&self, view_id: i64) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let table_id: i64 =
            sqlx::query_scalar("SELECT table_id FROM teabloom_meta.views WHERE id = $1")
                .bind(view_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| CoreError::ConstraintViolation(format!("view {view_id} not found")))?;

        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM teabloom_meta.views WHERE table_id = $1")
                .bind(table_id)
                .fetch_one(&mut *tx)
                .await?;
        if count <= 1 {
            return Err(CoreError::ConstraintViolation(
                "cannot delete the last remaining view of a table".to_string(),
            ));
        }

        sqlx::query("DELETE FROM teabloom_meta.views WHERE id = $1")
            .bind(view_id)
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;
        Ok(())
    }

    /// Persist a DockArea layout JSON under `name` in `teabloom_meta.pages`.
    pub async fn save_page_layout(
        &self,
        name: &str,
        dock_state_json: &serde_json::Value,
    ) -> Result<PageLayout> {
        let row = sqlx::query(
            r#"
            INSERT INTO teabloom_meta.pages (name, dock_state_json, updated_at)
            VALUES ($1, $2, now())
            ON CONFLICT (name) DO UPDATE
            SET dock_state_json = EXCLUDED.dock_state_json,
                updated_at = now()
            RETURNING id, name, dock_state_json, updated_at
            "#,
        )
        .bind(name)
        .bind(dock_state_json)
        .fetch_one(&self.pool)
        .await?;

        Ok(PageLayout {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            dock_state_json: row.try_get("dock_state_json")?,
            updated_at: row.try_get("updated_at")?,
        })
    }

    pub async fn load_page_layout(&self, name: &str) -> Result<Option<PageLayout>> {
        let row = sqlx::query(
            r#"
            SELECT id, name, dock_state_json, updated_at
            FROM teabloom_meta.pages
            WHERE name = $1
            "#,
        )
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;

        match row {
            Some(r) => Ok(Some(PageLayout {
                id: r.try_get("id")?,
                name: r.try_get("name")?,
                dock_state_json: r.try_get("dock_state_json")?,
                updated_at: r.try_get("updated_at")?,
            })),
            None => Ok(None),
        }
    }

    pub async fn list_widget_links(&self, page_id: i64) -> Result<Vec<WidgetLink>> {
        let rows = sqlx::query(
            r#"
            SELECT id, page_id, source_widget_id, target_widget_id, link_kind, target_column_name
            FROM teabloom_meta.widget_links
            WHERE page_id = $1
            ORDER BY id ASC
            "#,
        )
        .bind(page_id)
        .fetch_all(&self.pool)
        .await?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let kind_str: String = r.try_get("link_kind")?;
            out.push(WidgetLink {
                id: r.try_get("id")?,
                page_id: r.try_get("page_id")?,
                source_widget_id: r.try_get("source_widget_id")?,
                target_widget_id: r.try_get("target_widget_id")?,
                link_kind: WidgetLinkKind::parse(&kind_str)?,
                target_column_name: r.try_get("target_column_name")?,
            });
        }
        Ok(out)
    }

    pub async fn replace_widget_links(
        &self,
        page_id: i64,
        links: &[WidgetLink],
    ) -> Result<Vec<WidgetLink>> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM teabloom_meta.widget_links WHERE page_id = $1")
            .bind(page_id)
            .execute(&mut *tx)
            .await?;

        let mut saved = Vec::with_capacity(links.len());
        for link in links {
            let id: i64 = sqlx::query_scalar(
                r#"
                INSERT INTO teabloom_meta.widget_links
                    (page_id, source_widget_id, target_widget_id, link_kind, target_column_name)
                VALUES ($1, $2, $3, $4, $5)
                RETURNING id
                "#,
            )
            .bind(page_id)
            .bind(&link.source_widget_id)
            .bind(&link.target_widget_id)
            .bind(link.link_kind.as_str())
            .bind(&link.target_column_name)
            .fetch_one(&mut *tx)
            .await?;
            saved.push(WidgetLink {
                id,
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

    /// Idempotently seed the sample `suppliers`, `todos`, and `inventory` tables.
    /// Also upgrades existing V0.1 `todos` / `inventory` tables with default V0.2 formula columns
    /// without altering existing user data.
    pub async fn seed_sample_tables(&self) -> Result<Vec<String>> {
        let existing: Vec<String> = sqlx::query_scalar("SELECT name FROM teabloom_meta.tables")
            .fetch_all(&self.pool)
            .await?;

        let mut created = Vec::new();
        if !existing.iter().any(|n| n == "suppliers") {
            let schema = self.create_table(&suppliers_table_def()).await?;
            self.insert_seed_rows(&schema, sample_suppliers_rows())
                .await?;
            created.push("suppliers".to_string());
        }
        if !existing.iter().any(|n| n == "todos") {
            let schema = self.create_table(&todos_table_def()).await?;
            self.insert_seed_rows(&schema, sample_todos_rows()).await?;
            created.push("todos".to_string());
        } else {
            // Upgrade V0.1 todos table cleanly if `progress` formula column is missing.
            let schema = self.load_table_schema("todos").await?;
            if schema.column_by_name("progress").is_none()
                && schema.column_by_name("done").is_some()
            {
                let _ = self
                    .upsert_formula_column(
                        "todos",
                        "progress",
                        "Progress %",
                        "children.length === 0 ? (row.done ? 100 : 0) : Math.round(sum(children.map(c => c.progress)) / children.length)",
                        Some("%".to_string()),
                    )
                    .await;
            }
        }
        if !existing.iter().any(|n| n == "inventory") {
            let schema = self.create_table(&inventory_table_def()).await?;
            self.insert_seed_rows(&schema, sample_inventory_rows())
                .await?;
            created.push("inventory".to_string());
        } else {
            // Upgrade V0.1 inventory table cleanly with sample tree rollup formulas if missing.
            let schema = self.load_table_schema("inventory").await?;
            if schema.column_by_name("total_qty").is_none()
                && schema.column_by_name("qty").is_some()
            {
                let _ = self
                    .upsert_formula_column(
                        "inventory",
                        "total_qty",
                        "Tree Qty",
                        "(row.qty ?? 0) + sum(children.map(c => c.total_qty))",
                        None,
                    )
                    .await;
            }
            if schema.column_by_name("stock_value").is_none()
                && schema.column_by_name("qty").is_some()
                && schema.column_by_name("unit_price").is_some()
            {
                let _ = self
                    .upsert_formula_column(
                        "inventory",
                        "stock_value",
                        "Stock Value",
                        "round((row.qty ?? 0) * (row.unit_price ?? 0) + sum(children.map(c => c.stock_value)), 2)",
                        Some("¥".to_string()),
                    )
                    .await;
            }
        }
        Ok(created)
    }

    /// Create and populate a 4-level stress-test inventory table in PostgreSQL (e.g. 10,000 rows).
    pub async fn seed_stress_table(&self, table_name: &str, total_rows: usize) -> Result<usize> {
        let existing: Option<i64> =
            sqlx::query_scalar("SELECT id FROM teabloom_meta.tables WHERE name = $1")
                .bind(table_name)
                .fetch_optional(&self.pool)
                .await?;
        if existing.is_some() {
            return Ok(0);
        }

        let def = crate::seed::stress_inventory_table_def(table_name, total_rows);
        let schema = self.create_table(&def).await?;

        let snap = crate::seed::build_stress_test_snapshot(total_rows);
        let fq_table = qualified_data_table(&schema.name)?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT set_config('teabloom.audit_skip', 'on', true)")
            .execute(&mut *tx)
            .await?;

        // Insert rows in ID order so parent IDs always exist first; preserve deterministic IDs.
        let mut sorted_rows: Vec<&RowData> = snap.rows.values().collect();
        sorted_rows.sort_by_key(|r| r.id);

        for chunk in sorted_rows.chunks(250) {
            let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new(format!(
                "INSERT INTO {fq_table} \
                 (id, parent_id, sort_order, name, sku, node_type, status, qty, min_qty, unit_price, updated_date) "
            ));
            qb.push_values(chunk, |mut b, r| {
                b.push_bind(r.id)
                    .push_bind(r.parent_id)
                    .push_bind(r.sort_order)
                    .push_bind(cell_as_opt_text(r.get("name")))
                    .push_bind(cell_as_opt_text(r.get("sku")))
                    .push_bind(cell_as_opt_text(r.get("node_type")))
                    .push_bind(cell_as_opt_text(r.get("status")))
                    .push_bind(cell_as_opt_int(r.get("qty")))
                    .push_bind(cell_as_opt_int(r.get("min_qty")))
                    .push_bind(cell_as_opt_num(r.get("unit_price")))
                    .push_bind(cell_as_opt_date(r.get("updated_date")));
            });
            qb.build().execute(&mut *tx).await?;
        }

        // Advance sequence past manually inserted IDs.
        let seq_sql = format!(
            "SELECT setval(pg_get_serial_sequence('{fq_table}', 'id'), COALESCE((SELECT MAX(id) FROM {fq_table}), 1), true)"
        );
        sqlx::query(&seq_sql).execute(&mut *tx).await?;

        tx.commit().await?;
        Ok(sorted_rows.len())
    }

    /// Execute up to [`MAX_BATCH_ROW_OPS`] ordered row operations inside a single atomic
    /// PostgreSQL transaction sharing one `batch_id` in `teabloom_meta.row_audit_log`.
    pub async fn batch_write_rows(
        &self,
        table_name: &str,
        ops: &[BatchRowOp],
        audit_override: Option<&AuditContext>,
    ) -> Result<BatchWriteResult> {
        validate_batch_ops_structure(ops)?;
        let schema = self.load_table_schema(table_name).await?;
        let fq_table = qualified_data_table(&schema.name)?;

        let mut base_audit = audit_override.cloned().unwrap_or_else(|| self.default_audit.clone());
        if base_audit.detail.is_none() {
            base_audit.detail = Some("batch_write_rows".to_string());
        }
        let (mut tx, batch_id) = self.begin_audited_batch_tx(&base_audit).await?;

        let mut ref_map: BTreeMap<String, RowId> = BTreeMap::new();
        let mut next_order_cache: HashMap<Option<RowId>, f64> = HashMap::new();
        let mut results = Vec::with_capacity(ops.len());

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
                            if fetch_row_by_id_in_tx(&mut tx, &schema, *pid)
                                .await?
                                .is_none()
                            {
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
                        (Some(_), Some(_)) => unreachable!("validated by validate_batch_ops_structure"),
                    };

                    let typed = parse_json_values_strict(&schema, values)
                        .map_err(|e| prefix_batch_err(op_index, e))?;
                    let order = match sort_order {
                        Some(o) => *o,
                        None => {
                            next_sort_order_in_tx(
                                &mut tx,
                                &fq_table,
                                resolved_parent,
                                &mut next_order_cache,
                            )
                            .await?
                        }
                    };
                    let row =
                        create_row_in_tx(&mut tx, &schema, &typed, resolved_parent, order)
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
                    let row_id = resolve_batch_target_id(op_index, *id, client_ref.as_deref(), &ref_map)?;
                    let typed = parse_json_values_strict(&schema, patch)
                        .map_err(|e| prefix_batch_err(op_index, e))?;
                    let version = match expected_row_version {
                        Some(v) => *v,
                        None => fetch_row_by_id_in_tx(&mut tx, &schema, row_id)
                            .await?
                            .ok_or_else(|| {
                                CoreError::ConstraintViolation(format!(
                                    "batch op #{op_index}: row {row_id} not found in table `{table_name}`"
                                ))
                            })?
                            .row_version,
                    };
                    let row = if typed.is_empty() {
                        fetch_row_by_id_in_tx(&mut tx, &schema, row_id)
                            .await?
                            .ok_or_else(|| {
                                CoreError::ConstraintViolation(format!(
                                    "batch op #{op_index}: row {row_id} not found"
                                ))
                            })?
                    } else {
                        update_row_in_tx(&mut tx, &schema, row_id, &typed, version)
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
                    let deleted = delete_row_in_tx(&mut tx, &schema, *id, *child_policy)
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
                    let row_id = resolve_batch_target_id(op_index, *id, client_ref.as_deref(), &ref_map)?;
                    let resolved_parent = match (new_parent_id, new_parent_ref) {
                        (Some(pid), None) => {
                            if fetch_row_by_id_in_tx(&mut tx, &schema, *pid)
                                .await?
                                .is_none()
                            {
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
                        (Some(_), Some(_)) => unreachable!("validated by validate_batch_ops_structure"),
                    };
                    let order = match new_sort_order {
                        Some(o) => *o,
                        None => {
                            next_sort_order_in_tx(
                                &mut tx,
                                &fq_table,
                                resolved_parent,
                                &mut next_order_cache,
                            )
                            .await?
                        }
                    };
                    let row = move_node_in_tx(&mut tx, &schema, row_id, resolved_parent, order, &[])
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
                    let row_id = resolve_batch_target_id(op_index, *id, client_ref.as_deref(), &ref_map)?;
                    let row = adjust_numeric_in_tx(
                        &mut tx, &schema, row_id, column, *delta, *min_value, *max_value,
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
        })
    }

    /// Atomically import 1..=5,000 pre-validated rows inside a single PostgreSQL transaction.
    ///
    /// Rows are inserted depth-by-depth using multi-row `INSERT ... VALUES (...), (...) RETURNING`
    /// chunks so parent `RowId`s are always materialized before children while keeping bound
    /// parameter counts well below PostgreSQL's 65,535 limit. Any SQL or constraint failure drops
    /// the transaction and rolls back all rows and audit entries together.
    pub async fn import_rows_atomic(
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

        let fq_table = qualified_data_table(&schema.name)?;
        let select_cols = build_select_list(schema)?;
        let phys_cols: Vec<&ColumnSchema> = schema
            .columns
            .iter()
            .filter(|c| !c.is_virtual())
            .collect();

        let mut insert_col_names = Vec::with_capacity(2 + phys_cols.len());
        insert_col_names.push("parent_id".to_string());
        insert_col_names.push("sort_order".to_string());
        for col in &phys_cols {
            insert_col_names.push(quote_ident(&col.name)?);
        }
        let insert_cols_sql = insert_col_names.join(", ");

        let params_per_row = (2 + phys_cols.len()).max(1);
        let chunk_size = (60_000 / params_per_row).clamp(1, 100);

        let audit = audit_override
            .cloned()
            .unwrap_or_else(|| self.default_audit.clone());
        let (mut tx, batch_id) = self.begin_audited_batch_tx(&audit).await?;

        let mut source_to_db_id: HashMap<String, RowId> = HashMap::with_capacity(plan.rows.len());
        let mut created_ids: std::collections::HashSet<RowId> =
            std::collections::HashSet::with_capacity(plan.rows.len());
        let mut sort_cache: HashMap<Option<RowId>, f64> = HashMap::new();
        let mut inserted_rows: Vec<RowData> = Vec::with_capacity(plan.rows.len());

        // Iterate contiguous slices grouped by `depth` so all parents from earlier depths are
        // already resolved in `source_to_db_id`.
        let mut idx = 0usize;
        while idx < plan.rows.len() {
            let layer_depth = plan.rows[idx].depth;
            let mut layer_end = idx + 1;
            while layer_end < plan.rows.len() && plan.rows[layer_end].depth == layer_depth {
                layer_end += 1;
            }
            let layer = &plan.rows[idx..layer_end];

            for chunk in layer.chunks(chunk_size) {
                let mut resolved_meta: Vec<(Option<RowId>, f64)> = Vec::with_capacity(chunk.len());
                for planned in chunk {
                    let parent_id = if plan.restore_hierarchy {
                        match planned.parent_source_key.as_deref() {
                            Some(pk) => {
                                let pid = source_to_db_id.get(pk).copied().ok_or_else(|| {
                                    CoreError::ConstraintViolation(format!(
                                        "parent source ID `{pk}` was not materialized before child on line {}",
                                        planned.source_line
                                    ))
                                })?;
                                Some(pid)
                            }
                            None => None,
                        }
                    } else {
                        None
                    };

                    let sort_order = if let Some(pid) = parent_id
                        && created_ids.contains(&pid)
                    {
                        let entry = sort_cache.entry(Some(pid)).or_insert(0.0);
                        *entry += SORT_ORDER_STEP;
                        *entry
                    } else {
                        next_sort_order_in_tx(&mut tx, &fq_table, parent_id, &mut sort_cache)
                            .await?
                    };
                    resolved_meta.push((parent_id, sort_order));
                }

                let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new(format!(
                    "INSERT INTO {fq_table} ({insert_cols_sql}) VALUES "
                ));
                for (row_pos, (planned, &(parent_id, sort_order))) in
                    chunk.iter().zip(resolved_meta.iter()).enumerate()
                {
                    if row_pos > 0 {
                        qb.push(", ");
                    }
                    qb.push("(");
                    qb.push_bind(parent_id);
                    qb.push(", ");
                    qb.push_bind(sort_order);
                    for col in &phys_cols {
                        qb.push(", ");
                        let val = planned
                            .values
                            .get(&col.name)
                            .cloned()
                            .unwrap_or(CellValue::Null);
                        push_cell_bind(&mut qb, col, val)?;
                    }
                    qb.push(")");
                }
                qb.push(format!(" RETURNING {select_cols}"));

                let pg_rows = qb.build().fetch_all(&mut *tx).await?;
                if pg_rows.len() != chunk.len() {
                    return Err(CoreError::ConstraintViolation(format!(
                        "expected {} inserted rows from RETURNING, got {}",
                        chunk.len(),
                        pg_rows.len()
                    )));
                }

                for (planned, pg_row) in chunk.iter().zip(pg_rows.iter()) {
                    let row = decode_row(pg_row, schema)?;
                    created_ids.insert(row.id);
                    if plan.restore_hierarchy
                        && let Some(ref sk) = planned.source_key
                    {
                        source_to_db_id.insert(sk.clone(), row.id);
                    }
                    inserted_rows.push(row);
                }
            }

            idx = layer_end;
        }

        tx.commit().await?;

        Ok(ImportCommitResult {
            table: schema.name.clone(),
            batch_id,
            inserted_count: inserted_rows.len(),
            inserted_rows,
        })
    }

    /// Delete an arbitrary number of root rows inside a single audited PostgreSQL transaction.
    ///
    /// Used for atomic single-transaction Undo of >200-row imports without splitting across
    /// `MAX_BATCH_ROW_OPS` chunks.
    pub async fn delete_rows_by_ids(
        &self,
        schema: &TableSchema,
        root_ids: &[RowId],
        policy: ChildDeletePolicy,
        audit_override: Option<&AuditContext>,
    ) -> Result<u64> {
        if root_ids.is_empty() {
            return Ok(0);
        }

        let fq_table = qualified_data_table(&schema.name)?;
        let audit = audit_override
            .cloned()
            .unwrap_or_else(|| self.default_audit.clone());
        let (mut tx, _) = self.begin_audited_batch_tx(&audit).await?;

        let deleted = match policy {
            ChildDeletePolicy::Cascade => {
                let del_sql = format!(
                    r#"
                    WITH RECURSIVE sub(id) AS (
                        SELECT id FROM {fq_table} WHERE id = ANY($1)
                        UNION ALL
                        SELECT t.id FROM {fq_table} t JOIN sub s ON t.parent_id = s.id
                    )
                    DELETE FROM {fq_table} WHERE id IN (SELECT id FROM sub)
                    "#
                );
                sqlx::query(&del_sql)
                    .bind(root_ids)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected()
            }
            ChildDeletePolicy::Reject | ChildDeletePolicy::Reparent => {
                let mut total = 0u64;
                for &rid in root_ids {
                    total += delete_row_in_tx(&mut tx, schema, rid, policy).await?;
                }
                total
            }
        };

        tx.commit().await?;
        Ok(deleted)
    }

    /// Atomically execute a validated TSV/Excel paste plan (existing row updates with optimistic
    /// locking + bottom-of-table root row inserts) inside a single audited PostgreSQL transaction.
    ///
    /// Any `VersionConflict`, constraint failure, or SQL error drops the transaction and rolls
    /// back every update, insert, and audit log entry together.
    pub async fn paste_rows_atomic(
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

        let fq_table = qualified_data_table(&schema.name)?;
        let select_cols = build_select_list(schema)?;
        let phys_cols: Vec<&ColumnSchema> = schema
            .columns
            .iter()
            .filter(|c| !c.is_virtual())
            .collect();

        let audit = audit_override
            .cloned()
            .unwrap_or_else(|| self.default_audit.clone());
        let (mut tx, batch_id) = self.begin_audited_batch_tx(&audit).await?;

        let mut updated_rows = Vec::with_capacity(plan.updates.len());
        for upd in &plan.updates {
            if upd.patch.is_empty() {
                continue;
            }
            let row = update_row_in_tx(
                &mut tx,
                schema,
                upd.row_id,
                &upd.patch,
                upd.expected_row_version,
            )
            .await?;
            updated_rows.push(row);
        }

        let mut inserted_rows = Vec::with_capacity(plan.inserts.len());
        if !plan.inserts.is_empty() {
            let mut insert_col_names = Vec::with_capacity(2 + phys_cols.len());
            insert_col_names.push("parent_id".to_string());
            insert_col_names.push("sort_order".to_string());
            for col in &phys_cols {
                insert_col_names.push(quote_ident(&col.name)?);
            }
            let insert_cols_sql = insert_col_names.join(", ");

            let params_per_row = (2 + phys_cols.len()).max(1);
            let chunk_size = (60_000 / params_per_row).clamp(1, 100);
            let mut sort_cache: HashMap<Option<RowId>, f64> = HashMap::new();

            for chunk in plan.inserts.chunks(chunk_size) {
                let mut orders = Vec::with_capacity(chunk.len());
                for _ in chunk {
                    let order =
                        next_sort_order_in_tx(&mut tx, &fq_table, None, &mut sort_cache).await?;
                    orders.push(order);
                }

                let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new(format!(
                    "INSERT INTO {fq_table} ({insert_cols_sql}) VALUES "
                ));
                for (row_pos, (planned, &sort_order)) in
                    chunk.iter().zip(orders.iter()).enumerate()
                {
                    if row_pos > 0 {
                        qb.push(", ");
                    }
                    qb.push("(");
                    qb.push_bind(None::<RowId>);
                    qb.push(", ");
                    qb.push_bind(sort_order);
                    for col in &phys_cols {
                        qb.push(", ");
                        let val = planned
                            .values
                            .get(&col.name)
                            .cloned()
                            .unwrap_or(CellValue::Null);
                        push_cell_bind(&mut qb, col, val)?;
                    }
                    qb.push(")");
                }
                qb.push(format!(" RETURNING {select_cols}"));

                let pg_rows = qb.build().fetch_all(&mut *tx).await?;
                if pg_rows.len() != chunk.len() {
                    return Err(CoreError::ConstraintViolation(format!(
                        "expected {} inserted rows from RETURNING, got {}",
                        chunk.len(),
                        pg_rows.len()
                    )));
                }
                for pg_row in &pg_rows {
                    inserted_rows.push(decode_row(pg_row, schema)?);
                }
            }
        }

        tx.commit().await?;

        Ok(PasteCommitResult {
            table: schema.name.clone(),
            batch_id,
            updated_rows,
            inserted_rows,
        })
    }

    /// Atomically undo or redo a composite `BatchPaste` operation inside a single audited
    /// PostgreSQL transaction:
    /// - Reverts/reapplies multi-column cell updates on existing rows.
    /// - Deletes appended rows (Undo) or restores them with original `RowId`s (Redo).
    pub async fn apply_paste_undo_redo_atomic(
        &self,
        schema: &TableSchema,
        updates: &[(RowId, BTreeMap<String, CellValue>)],
        delete_ids: &[RowId],
        restore_rows: &[RowData],
        audit_override: Option<&AuditContext>,
    ) -> Result<PasteUndoRedoResult> {
        let fq_table = qualified_data_table(&schema.name)?;
        let select_cols = build_select_list(schema)?;
        let audit = audit_override
            .cloned()
            .unwrap_or_else(|| self.default_audit.clone());
        let (mut tx, _) = self.begin_audited_batch_tx(&audit).await?;

        let mut updated_rows = Vec::with_capacity(updates.len());
        for (row_id, patch) in updates {
            if patch.is_empty() {
                continue;
            }
            let mut qb: QueryBuilder<'_, Postgres> =
                QueryBuilder::new(format!("UPDATE {fq_table} SET "));
            let mut first = true;
            for (name, val) in patch {
                let Some(col) = schema.column_by_name(name) else {
                    continue;
                };
                if col.is_virtual() {
                    continue;
                }
                if !first {
                    qb.push(", ");
                }
                first = false;
                qb.push(format!("{} = ", quote_ident(&col.name)?));
                push_cell_bind(&mut qb, col, val.clone())?;
            }
            if first {
                continue;
            }
            qb.push(", row_version = row_version + 1, updated_at = now() WHERE id = ");
            qb.push_bind(*row_id);
            qb.push(format!(" RETURNING {select_cols}"));
            if let Some(pg_row) = qb.build().fetch_optional(&mut *tx).await? {
                updated_rows.push(decode_row(&pg_row, schema)?);
            }
        }

        let deleted_count = if !delete_ids.is_empty() {
            let del_sql = format!(
                r#"
                WITH RECURSIVE sub(id) AS (
                    SELECT id FROM {fq_table} WHERE id = ANY($1)
                    UNION ALL
                    SELECT t.id FROM {fq_table} t JOIN sub s ON t.parent_id = s.id
                )
                DELETE FROM {fq_table} WHERE id IN (SELECT id FROM sub)
                "#
            );
            sqlx::query(&del_sql)
                .bind(delete_ids)
                .execute(&mut *tx)
                .await?
                .rows_affected()
        } else {
            0
        };

        let mut restored_rows = Vec::with_capacity(restore_rows.len());
        if !restore_rows.is_empty() {
            for row in restore_rows {
                let mut col_names = vec![
                    "id".to_string(),
                    "parent_id".to_string(),
                    "sort_order".to_string(),
                ];
                let mut bound_cols: Vec<(&ColumnSchema, CellValue)> = Vec::new();
                for col in &schema.columns {
                    if col.is_formula || col.col_type == ColType::Formula {
                        continue;
                    }
                    if let Some(val) = row.values.get(&col.name) {
                        col_names.push(quote_ident(&col.name)?);
                        bound_cols.push((col, val.clone()));
                    }
                }

                let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new(format!(
                    "INSERT INTO {fq_table} ({}) VALUES (",
                    col_names.join(", ")
                ));
                qb.push_bind(row.id);
                qb.push(", ");
                qb.push_bind(row.parent_id);
                qb.push(", ");
                qb.push_bind(row.sort_order);
                for (col, val) in bound_cols {
                    qb.push(", ");
                    push_cell_bind(&mut qb, col, val)?;
                }
                qb.push(format!(
                    ") ON CONFLICT (id) DO NOTHING RETURNING {select_cols}"
                ));

                if let Some(pg_row) = qb.build().fetch_optional(&mut *tx).await? {
                    restored_rows.push(decode_row(&pg_row, schema)?);
                }
            }

            let seq_sql = format!(
                "SELECT setval(pg_get_serial_sequence($1, 'id'), \
                 COALESCE((SELECT MAX(id) FROM {fq_table}), 1), true)"
            );
            let _ = sqlx::query_scalar::<_, Option<i64>>(&seq_sql)
                .bind(&fq_table)
                .fetch_one(&mut *tx)
                .await?;
        }

        tx.commit().await?;

        Ok(PasteUndoRedoResult {
            updated_rows,
            restored_rows,
            deleted_count,
        })
    }

    // -----------------------------------------------------------------------
    // Row-Level Audit Log Queries & Schema-Drift-Safe Rollback
    // -----------------------------------------------------------------------

    pub async fn list_row_history(
        &self,
        table_name: &str,
        row_id: RowId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<RowAuditEntry>> {
        validate_table_name(table_name)?;
        let capped_limit = limit.clamp(1, 200) as i64;
        let rows = sqlx::query(
            r#"
            SELECT id, table_name, row_id, op, actor_source, actor_detail, batch_id,
                   row_version, before_data, after_data, changed_fields, created_at
            FROM teabloom_meta.row_audit_log
            WHERE table_name = $1 AND row_id = $2
            ORDER BY id DESC
            LIMIT $3 OFFSET $4
            "#,
        )
        .bind(table_name)
        .bind(row_id)
        .bind(capped_limit)
        .bind(offset as i64)
        .fetch_all(&self.pool)
        .await?;

        rows.iter().map(decode_audit_entry).collect()
    }

    pub async fn list_table_recent_audit(
        &self,
        table_name: &str,
        actor_filter: Option<ActorSource>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<RowAuditEntry>> {
        validate_table_name(table_name)?;
        let capped_limit = limit.clamp(1, 200) as i64;
        let rows = match actor_filter {
            Some(actor) => {
                sqlx::query(
                    r#"
                    SELECT id, table_name, row_id, op, actor_source, actor_detail, batch_id,
                           row_version, before_data, after_data, changed_fields, created_at
                    FROM teabloom_meta.row_audit_log
                    WHERE table_name = $1 AND actor_source = $2
                    ORDER BY id DESC
                    LIMIT $3 OFFSET $4
                    "#,
                )
                .bind(table_name)
                .bind(actor.as_str())
                .bind(capped_limit)
                .bind(offset as i64)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query(
                    r#"
                    SELECT id, table_name, row_id, op, actor_source, actor_detail, batch_id,
                           row_version, before_data, after_data, changed_fields, created_at
                    FROM teabloom_meta.row_audit_log
                    WHERE table_name = $1
                    ORDER BY id DESC
                    LIMIT $2 OFFSET $3
                    "#,
                )
                .bind(table_name)
                .bind(capped_limit)
                .bind(offset as i64)
                .fetch_all(&self.pool)
                .await?
            }
        };

        rows.iter().map(decode_audit_entry).collect()
    }

    pub async fn get_audit_entry(&self, audit_id: i64) -> Result<Option<RowAuditEntry>> {
        let row = sqlx::query(
            r#"
            SELECT id, table_name, row_id, op, actor_source, actor_detail, batch_id,
                   row_version, before_data, after_data, changed_fields, created_at
            FROM teabloom_meta.row_audit_log
            WHERE id = $1
            "#,
        )
        .bind(audit_id)
        .fetch_optional(&self.pool)
        .await?;

        row.as_ref().map(decode_audit_entry).transpose()
    }

    /// Roll back a single row to the state immediately *before* the given `audit_id` entry.
    ///
    /// Handles schema drift gracefully: dropped or type-incompatible columns are skipped and
    /// reported in `skipped_columns`, and missing/cyclic former parents safely fall back to root.
    pub async fn rollback_row_to_audit(
        &self,
        audit_id: i64,
        detail: Option<&str>,
    ) -> Result<RollbackResult> {
        let entry = self.get_audit_entry(audit_id).await?.ok_or_else(|| {
            CoreError::ConstraintViolation(format!("audit entry {audit_id} not found"))
        })?;
        let schema = self.load_table_schema(&entry.table_name).await?;
        let fq_table = qualified_data_table(&schema.name)?;
        let select_cols = build_select_list(&schema)?;

        let audit_ctx = AuditContext::rollback(
            detail
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("rollback:audit#{audit_id}")),
        );
        let (mut tx, _) = self.begin_audited_batch_tx(&audit_ctx).await?;

        // Case A: Reverting an insertion (no `before_data` snapshot).
        let Some(before_map) = entry.before_data.as_ref() else {
            let exists = fetch_row_by_id_in_tx(&mut tx, &schema, entry.row_id)
                .await?
                .is_some();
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
            let _ =
                delete_row_in_tx(&mut tx, &schema, entry.row_id, ChildDeletePolicy::Reparent)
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

        let existing_row = fetch_row_by_id_in_tx(&mut tx, &schema, entry.row_id).await?;
        let mut parent_reset_to_root = false;

        if let Some(pid) = parent_id {
            let parent_exists = fetch_row_by_id_in_tx(&mut tx, &schema, pid)
                .await?
                .is_some();
            let would_cycle = if !parent_exists {
                false
            } else if existing_row.is_some() {
                check_parent_cycle_in_tx(&mut tx, &fq_table, entry.row_id, pid).await?
            } else {
                pid == entry.row_id
            };
            if !parent_exists || would_cycle {
                parent_id = None;
                parent_reset_to_root = true;
            }
        }

        let (restored_row, action) = if existing_row.is_some() {
            let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new(format!(
                "UPDATE {fq_table} SET parent_id = "
            ));
            qb.push_bind(parent_id);
            qb.push(", sort_order = ");
            qb.push_bind(sort_order);
            for (col_name, val) in typed_values {
                if let Some(col) = schema.column_by_name(&col_name)
                    && !col.is_virtual()
                {
                    qb.push(format!(", {} = ", quote_ident(&col.name)?));
                    push_cell_bind(&mut qb, col, val)?;
                }
            }
            qb.push(", row_version = row_version + 1, updated_at = now() WHERE id = ");
            qb.push_bind(entry.row_id);
            qb.push(format!(" RETURNING {select_cols}"));
            let pg_row = qb.build().fetch_one(&mut *tx).await?;
            (decode_row(&pg_row, &schema)?, "restored_values".to_string())
        } else {
            let mut col_names = vec![
                "id".to_string(),
                "parent_id".to_string(),
                "sort_order".to_string(),
            ];
            let mut bound_cols: Vec<(&ColumnSchema, CellValue)> = Vec::new();
            for col in &schema.columns {
                if col.is_virtual() {
                    continue;
                }
                if let Some(val) = typed_values.get(&col.name) {
                    col_names.push(quote_ident(&col.name)?);
                    bound_cols.push((col, val.clone()));
                }
            }

            let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new(format!(
                "INSERT INTO {fq_table} ({}) VALUES (",
                col_names.join(", ")
            ));
            qb.push_bind(entry.row_id);
            qb.push(", ");
            qb.push_bind(parent_id);
            qb.push(", ");
            qb.push_bind(sort_order);
            for (col, val) in bound_cols {
                qb.push(", ");
                push_cell_bind(&mut qb, col, val)?;
            }
            qb.push(format!(") RETURNING {select_cols}"));

            let pg_row = qb.build().fetch_one(&mut *tx).await?;

            let seq_sql = format!(
                "SELECT setval(pg_get_serial_sequence($1, 'id'), \
                 COALESCE((SELECT MAX(id) FROM {fq_table}), 1), true)"
            );
            let _ = sqlx::query_scalar::<_, Option<i64>>(&seq_sql)
                .bind(&fq_table)
                .fetch_one(&mut *tx)
                .await?;

            (decode_row(&pg_row, &schema)?, "recreated_row".to_string())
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

    async fn insert_seed_rows(
        &self,
        schema: &TableSchema,
        specs: Vec<SeedRowSpec>,
    ) -> Result<()> {
        let mut key_to_id: HashMap<&'static str, RowId> = HashMap::new();
        for (idx, spec) in specs.into_iter().enumerate() {
            let parent_id = spec.parent_key.and_then(|pk| key_to_id.get(pk).copied());
            let row = self
                .create_row(
                    schema,
                    &spec.values,
                    parent_id,
                    ((idx + 1) as f64) * SORT_ORDER_STEP,
                )
                .await?;
            key_to_id.insert(spec.local_key, row.id);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// In-Transaction Row Mutation & Audit Helpers
// ---------------------------------------------------------------------------

async fn apply_audit_context_in_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    ctx: &AuditContext,
) -> Result<()> {
    sqlx::query(
        r#"
        SELECT
            set_config('teabloom.actor_source', $1, true),
            set_config('teabloom.actor_detail', $2, true),
            set_config('teabloom.batch_id', $3, true),
            set_config('teabloom.audit_op_override', $4, true)
        "#,
    )
    .bind(ctx.source.as_str())
    .bind(ctx.detail.as_deref().unwrap_or(""))
    .bind(ctx.batch_id.as_deref().unwrap_or(""))
    .bind(ctx.op_override.as_deref().unwrap_or(""))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn fetch_row_by_id_in_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    schema: &TableSchema,
    row_id: RowId,
) -> Result<Option<RowData>> {
    let fq_table = qualified_data_table(&schema.name)?;
    let select_cols = build_select_list(schema)?;
    let sql = format!("SELECT {select_cols} FROM {fq_table} WHERE id = $1");
    let row = sqlx::query(&sql)
        .bind(row_id)
        .fetch_optional(&mut **tx)
        .await?;
    match row {
        Some(r) => Ok(Some(decode_row(&r, schema)?)),
        None => Ok(None),
    }
}

async fn create_row_in_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    schema: &TableSchema,
    values: &BTreeMap<String, CellValue>,
    parent_id: Option<RowId>,
    sort_order: f64,
) -> Result<RowData> {
    let fq_table = qualified_data_table(&schema.name)?;
    let select_cols = build_select_list(schema)?;

    let mut col_names = vec!["parent_id".to_string(), "sort_order".to_string()];
    let mut bound_cols: Vec<(&ColumnSchema, CellValue)> = Vec::new();
    for (name, val) in values {
        let col = schema
            .column_by_name(name)
            .ok_or_else(|| CoreError::UnknownColumn {
                table: schema.name.clone(),
                column: name.clone(),
            })?;
        if col.is_formula {
            continue;
        }
        if col.is_system_timestamp() {
            return Err(CoreError::InvalidValue {
                column: col.name.clone(),
                expected: "writable column".to_string(),
                detail: "system timestamp columns are read-only".to_string(),
            });
        }
        col_names.push(quote_ident(&col.name)?);
        bound_cols.push((col, val.clone()));
    }

    let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new(format!(
        "INSERT INTO {fq_table} ({}) VALUES (",
        col_names.join(", ")
    ));
    qb.push_bind(parent_id);
    qb.push(", ");
    qb.push_bind(sort_order);
    for (col, val) in bound_cols {
        qb.push(", ");
        push_cell_bind(&mut qb, col, val)?;
    }
    qb.push(format!(") RETURNING {select_cols}"));

    let pg_row = qb.build().fetch_one(&mut **tx).await?;
    decode_row(&pg_row, schema)
}

async fn update_row_in_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    schema: &TableSchema,
    row_id: RowId,
    patch: &BTreeMap<String, CellValue>,
    expected_row_version: i64,
) -> Result<RowData> {
    let fq_table = qualified_data_table(&schema.name)?;
    let select_cols = build_select_list(schema)?;

    let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new(format!("UPDATE {fq_table} SET "));
    let mut first = true;
    for (name, val) in patch {
        let col = schema
            .column_by_name(name)
            .ok_or_else(|| CoreError::UnknownColumn {
                table: schema.name.clone(),
                column: name.clone(),
            })?;
        if col.is_formula {
            return Err(CoreError::InvalidValue {
                column: col.name.clone(),
                expected: "writable column".to_string(),
                detail: "formula columns are read-only".to_string(),
            });
        }
        if col.is_system_timestamp() {
            return Err(CoreError::InvalidValue {
                column: col.name.clone(),
                expected: "writable column".to_string(),
                detail: "system timestamp columns are read-only".to_string(),
            });
        }
        if !first {
            qb.push(", ");
        }
        first = false;
        qb.push(format!("{} = ", quote_ident(&col.name)?));
        push_cell_bind(&mut qb, col, val.clone())?;
    }

    qb.push(", row_version = row_version + 1, updated_at = now() WHERE id = ");
    qb.push_bind(row_id);
    qb.push(" AND row_version = ");
    qb.push_bind(expected_row_version);
    qb.push(format!(" RETURNING {select_cols}"));

    match qb.build().fetch_optional(&mut **tx).await? {
        Some(pg_row) => decode_row(&pg_row, schema),
        None => {
            let current_row = fetch_row_by_id_in_tx(tx, schema, row_id).await?;
            Err(CoreError::VersionConflict {
                row_id,
                expected_version: expected_row_version,
                current_row: current_row.map(Box::new),
            })
        }
    }
}

async fn adjust_numeric_in_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    schema: &TableSchema,
    row_id: RowId,
    column_name: &str,
    delta: f64,
    min_value: Option<f64>,
    max_value: Option<f64>,
) -> Result<RowData> {
    let col = schema
        .column_by_name(column_name)
        .ok_or_else(|| CoreError::UnknownColumn {
            table: schema.name.clone(),
            column: column_name.to_string(),
        })?;
    if !col.col_type.is_numeric() {
        return Err(CoreError::InvalidValue {
            column: col.name.clone(),
            expected: "integer or number column".to_string(),
            detail: format!("column type is `{}`", col.col_type.as_str()),
        });
    }

    let fq_table = qualified_data_table(&schema.name)?;
    let qcol = quote_ident(&col.name)?;
    let select_cols = build_select_list(schema)?;

    let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new(format!("UPDATE {fq_table} SET "));
    match col.col_type {
        ColType::Integer => {
            if delta.fract() != 0.0 {
                return Err(CoreError::InvalidValue {
                    column: col.name.clone(),
                    expected: "integer delta".to_string(),
                    detail: format!("delta {delta} has fractional component"),
                });
            }
            let delta_i = delta as i64;
            qb.push(format!("{qcol} = COALESCE({qcol}, 0) + "));
            qb.push_bind(delta_i);
            qb.push(", row_version = row_version + 1, updated_at = now() WHERE id = ");
            qb.push_bind(row_id);
            if let Some(min) = min_value {
                qb.push(format!(" AND (COALESCE({qcol}, 0) + "));
                qb.push_bind(delta_i);
                qb.push(") >= ");
                qb.push_bind(min.ceil() as i64);
            }
            if let Some(max) = max_value {
                qb.push(format!(" AND (COALESCE({qcol}, 0) + "));
                qb.push_bind(delta_i);
                qb.push(") <= ");
                qb.push_bind(max.floor() as i64);
            }
        }
        ColType::Number => {
            qb.push(format!("{qcol} = COALESCE({qcol}, 0) + "));
            qb.push_bind(delta);
            qb.push(", row_version = row_version + 1, updated_at = now() WHERE id = ");
            qb.push_bind(row_id);
            if let Some(min) = min_value {
                qb.push(format!(" AND (COALESCE({qcol}, 0) + "));
                qb.push_bind(delta);
                qb.push(") >= ");
                qb.push_bind(min);
            }
            if let Some(max) = max_value {
                qb.push(format!(" AND (COALESCE({qcol}, 0) + "));
                qb.push_bind(delta);
                qb.push(") <= ");
                qb.push_bind(max);
            }
        }
        _ => unreachable!(),
    }
    qb.push(format!(" RETURNING {select_cols}"));

    match qb.build().fetch_optional(&mut **tx).await? {
        Some(pg_row) => decode_row(&pg_row, schema),
        None => {
            if fetch_row_by_id_in_tx(tx, schema, row_id).await?.is_some() {
                Err(CoreError::ConstraintViolation(format!(
                    "adjust_numeric on `{}.{}` violated min/max bounds",
                    schema.name, col.name
                )))
            } else {
                Err(CoreError::ConstraintViolation(format!(
                    "row {row_id} not found in `{}`",
                    schema.name
                )))
            }
        }
    }
}

async fn check_parent_cycle_in_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    fq_table: &str,
    row_id: RowId,
    target_parent_id: RowId,
) -> Result<bool> {
    if target_parent_id == row_id {
        return Ok(true);
    }
    let cycle_sql = format!(
        r#"
        WITH RECURSIVE anc(id, parent_id) AS (
            SELECT id, parent_id FROM {fq_table} WHERE id = $1
            UNION ALL
            SELECT t.id, t.parent_id
            FROM {fq_table} t
            JOIN anc a ON t.id = a.parent_id
        )
        SELECT EXISTS(SELECT 1 FROM anc WHERE id = $2)
        "#
    );
    let creates_cycle: bool = sqlx::query_scalar(&cycle_sql)
        .bind(target_parent_id)
        .bind(row_id)
        .fetch_one(&mut **tx)
        .await?;
    Ok(creates_cycle)
}

async fn move_node_in_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    schema: &TableSchema,
    row_id: RowId,
    new_parent_id: Option<RowId>,
    new_sort_order: f64,
    sibling_rebalance: &[(RowId, f64)],
) -> Result<RowData> {
    if new_parent_id == Some(row_id) {
        return Err(CoreError::CycleDetected {
            row_id,
            target_parent_id: row_id,
        });
    }

    let fq_table = qualified_data_table(&schema.name)?;
    let select_cols = build_select_list(schema)?;

    if let Some(target_pid) = new_parent_id
        && check_parent_cycle_in_tx(tx, &fq_table, row_id, target_pid).await?
    {
        return Err(CoreError::CycleDetected {
            row_id,
            target_parent_id: target_pid,
        });
    }

    if !sibling_rebalance.is_empty() {
        let rebalance_sql =
            format!("UPDATE {fq_table} SET sort_order = $1, updated_at = now() WHERE id = $2");
        for &(sib_id, sib_order) in sibling_rebalance {
            sqlx::query(&rebalance_sql)
                .bind(sib_order)
                .bind(sib_id)
                .execute(&mut **tx)
                .await?;
        }
    }

    let update_sql = format!(
        "UPDATE {fq_table} \
         SET parent_id = $1, sort_order = $2, row_version = row_version + 1, updated_at = now() \
         WHERE id = $3 \
         RETURNING {select_cols}"
    );
    let pg_row = sqlx::query(&update_sql)
        .bind(new_parent_id)
        .bind(new_sort_order)
        .bind(row_id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(|| {
            CoreError::ConstraintViolation(format!("row {row_id} not found in `{}`", schema.name))
        })?;

    decode_row(&pg_row, schema)
}

async fn delete_row_in_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    schema: &TableSchema,
    row_id: RowId,
    policy: ChildDeletePolicy,
) -> Result<u64> {
    let fq_table = qualified_data_table(&schema.name)?;
    let deleted = match policy {
        ChildDeletePolicy::Reject => {
            let count_sql = format!("SELECT COUNT(*) FROM {fq_table} WHERE parent_id = $1");
            let child_count: i64 = sqlx::query_scalar(&count_sql)
                .bind(row_id)
                .fetch_one(&mut **tx)
                .await?;
            if child_count > 0 {
                return Err(CoreError::HasChildren {
                    row_id,
                    child_count: child_count as usize,
                });
            }
            let del_sql = format!("DELETE FROM {fq_table} WHERE id = $1");
            sqlx::query(&del_sql)
                .bind(row_id)
                .execute(&mut **tx)
                .await?
                .rows_affected()
        }
        ChildDeletePolicy::Reparent => {
            let parent_sql = format!("SELECT parent_id FROM {fq_table} WHERE id = $1");
            let grandparent: Option<Option<RowId>> = sqlx::query_scalar(&parent_sql)
                .bind(row_id)
                .fetch_optional(&mut **tx)
                .await?;
            let Some(grandparent_id) = grandparent else {
                return Ok(0);
            };
            let reparent_sql = format!(
                "UPDATE {fq_table} \
                 SET parent_id = $1, row_version = row_version + 1, updated_at = now() \
                 WHERE parent_id = $2"
            );
            sqlx::query(&reparent_sql)
                .bind(grandparent_id)
                .bind(row_id)
                .execute(&mut **tx)
                .await?;

            let del_sql = format!("DELETE FROM {fq_table} WHERE id = $1");
            sqlx::query(&del_sql)
                .bind(row_id)
                .execute(&mut **tx)
                .await?
                .rows_affected()
        }
        ChildDeletePolicy::Cascade => {
            let del_sql = format!(
                r#"
                WITH RECURSIVE sub(id) AS (
                    SELECT id FROM {fq_table} WHERE id = $1
                    UNION ALL
                    SELECT t.id FROM {fq_table} t JOIN sub s ON t.parent_id = s.id
                )
                DELETE FROM {fq_table} WHERE id IN (SELECT id FROM sub)
                "#
            );
            sqlx::query(&del_sql)
                .bind(row_id)
                .execute(&mut **tx)
                .await?
                .rows_affected()
        }
    };

    Ok(deleted)
}

async fn next_sort_order_in_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    fq_table: &str,
    parent_id: Option<RowId>,
    cache: &mut HashMap<Option<RowId>, f64>,
) -> Result<f64> {
    if let Some(last) = cache.get_mut(&parent_id) {
        *last += SORT_ORDER_STEP;
        return Ok(*last);
    }
    let sql = format!(
        "SELECT COALESCE(MAX(sort_order), 0.0)::DOUBLE PRECISION \
         FROM {fq_table} WHERE parent_id IS NOT DISTINCT FROM $1"
    );
    let max_order: f64 = sqlx::query_scalar(&sql)
        .bind(parent_id)
        .fetch_one(&mut **tx)
        .await?;
    let next = max_order + SORT_ORDER_STEP;
    cache.insert(parent_id, next);
    Ok(next)
}

/// Pure structural validation of a `batch_write_rows` operation list (size bounds, `client_ref`
/// uniqueness & ordering, and mutually exclusive ID/ref selectors).
pub fn validate_batch_ops_structure(ops: &[BatchRowOp]) -> Result<()> {
    if ops.is_empty() {
        return Err(CoreError::InvalidValue {
            column: "ops".to_string(),
            expected: format!("1..={MAX_BATCH_ROW_OPS} operations"),
            detail: "batch ops cannot be empty".to_string(),
        });
    }
    if ops.len() > MAX_BATCH_ROW_OPS {
        return Err(CoreError::InvalidValue {
            column: "ops".to_string(),
            expected: format!("at most {MAX_BATCH_ROW_OPS} operations"),
            detail: format!("received {} operations", ops.len()),
        });
    }

    let mut seen_refs = std::collections::HashSet::new();
    for (idx, op) in ops.iter().enumerate() {
        match op {
            BatchRowOp::Create {
                client_ref,
                parent_id,
                parent_ref,
                ..
            } => {
                if parent_id.is_some() && parent_ref.is_some() {
                    return Err(CoreError::ConstraintViolation(format!(
                        "batch op #{idx}: cannot specify both `parent_id` and `parent_ref`"
                    )));
                }
                if let Some(pref) = parent_ref {
                    let trimmed = pref.trim();
                    if trimmed.is_empty() || !seen_refs.contains(trimmed) {
                        return Err(CoreError::ConstraintViolation(format!(
                            "batch op #{idx}: `parent_ref` `{pref}` must reference an earlier `create` op's `client_ref`"
                        )));
                    }
                }
                if let Some(cref) = client_ref {
                    let trimmed = cref.trim();
                    if trimmed.is_empty() {
                        return Err(CoreError::InvalidValue {
                            column: "client_ref".to_string(),
                            expected: "non-empty string".to_string(),
                            detail: format!("batch op #{idx}: client_ref cannot be empty"),
                        });
                    }
                    if !seen_refs.insert(trimmed.to_string()) {
                        return Err(CoreError::ConstraintViolation(format!(
                            "batch op #{idx}: duplicate `client_ref` `{trimmed}`"
                        )));
                    }
                }
            }
            BatchRowOp::Update { id, client_ref, .. }
            | BatchRowOp::AdjustNumeric { id, client_ref, .. } => {
                validate_target_selector(idx, *id, client_ref.as_deref(), &seen_refs)?;
            }
            BatchRowOp::MoveNode {
                id,
                client_ref,
                new_parent_id,
                new_parent_ref,
                ..
            } => {
                validate_target_selector(idx, *id, client_ref.as_deref(), &seen_refs)?;
                if new_parent_id.is_some() && new_parent_ref.is_some() {
                    return Err(CoreError::ConstraintViolation(format!(
                        "batch op #{idx}: cannot specify both `new_parent_id` and `new_parent_ref`"
                    )));
                }
                if let Some(pref) = new_parent_ref {
                    let trimmed = pref.trim();
                    if trimmed.is_empty() || !seen_refs.contains(trimmed) {
                        return Err(CoreError::ConstraintViolation(format!(
                            "batch op #{idx}: `new_parent_ref` `{pref}` must reference an earlier `create` op's `client_ref`"
                        )));
                    }
                }
            }
            BatchRowOp::Delete { .. } => {}
        }
    }

    Ok(())
}

fn validate_target_selector(
    idx: usize,
    id: Option<RowId>,
    client_ref: Option<&str>,
    seen_refs: &std::collections::HashSet<String>,
) -> Result<()> {
    match (id, client_ref) {
        (Some(_), Some(_)) => Err(CoreError::ConstraintViolation(format!(
            "batch op #{idx}: cannot specify both `id` and `client_ref`"
        ))),
        (None, None) => Err(CoreError::ConstraintViolation(format!(
            "batch op #{idx}: must specify either `id` or `client_ref`"
        ))),
        (None, Some(cref)) => {
            let trimmed = cref.trim();
            if trimmed.is_empty() || !seen_refs.contains(trimmed) {
                return Err(CoreError::ConstraintViolation(format!(
                    "batch op #{idx}: `client_ref` `{cref}` must reference an earlier `create` op"
                )));
            }
            Ok(())
        }
        (Some(_), None) => Ok(()),
    }
}

fn resolve_batch_target_id(
    op_index: usize,
    id: Option<RowId>,
    client_ref: Option<&str>,
    ref_map: &BTreeMap<String, RowId>,
) -> Result<RowId> {
    match (id, client_ref) {
        (Some(rid), None) => Ok(rid),
        (None, Some(cref)) => ref_map.get(cref.trim()).copied().ok_or_else(|| {
            CoreError::ConstraintViolation(format!(
                "batch op #{op_index}: unknown client_ref `{cref}`"
            ))
        }),
        _ => Err(CoreError::ConstraintViolation(format!(
            "batch op #{op_index}: expected exactly one of `id` or `client_ref`"
        ))),
    }
}

fn parse_json_values_strict(
    schema: &TableSchema,
    raw: &serde_json::Map<String, serde_json::Value>,
) -> Result<BTreeMap<String, CellValue>> {
    let mut typed = BTreeMap::new();
    for (col_name, val) in raw {
        let col = schema
            .column_by_name(col_name)
            .ok_or_else(|| CoreError::UnknownColumn {
                table: schema.name.clone(),
                column: col_name.clone(),
            })?;
        let parsed = CellValue::from_json_for_column(col, val)?;
        typed.insert(col.name.clone(), parsed);
    }
    Ok(typed)
}

fn prefix_batch_err(op_index: usize, err: CoreError) -> CoreError {
    match err {
        CoreError::ConstraintViolation(msg) => {
            CoreError::ConstraintViolation(format!("batch op #{op_index}: {msg}"))
        }
        CoreError::InvalidValue {
            column,
            expected,
            detail,
        } => CoreError::InvalidValue {
            column,
            expected,
            detail: format!("batch op #{op_index}: {detail}"),
        },
        other => other,
    }
}

fn decode_audit_entry(row: &PgRow) -> Result<RowAuditEntry> {
    let actor_str: String = row.try_get("actor_source")?;
    let before_val: Option<serde_json::Value> = row.try_get("before_data")?;
    let after_val: Option<serde_json::Value> = row.try_get("after_data")?;
    let changed_val: serde_json::Value = row.try_get("changed_fields")?;

    let before_data = before_val.and_then(|v| v.as_object().cloned());
    let after_data = after_val.and_then(|v| v.as_object().cloned());
    let changed_fields = changed_val
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();

    Ok(RowAuditEntry {
        id: row.try_get("id")?,
        table_name: row.try_get("table_name")?,
        row_id: row.try_get("row_id")?,
        op: row.try_get("op")?,
        actor_source: ActorSource::parse(&actor_str),
        actor_detail: row.try_get("actor_detail")?,
        batch_id: row.try_get("batch_id")?,
        row_version: row.try_get("row_version")?,
        before_data,
        after_data,
        changed_fields,
        created_at: row.try_get("created_at")?,
    })
}

/// Extract `(parent_id, sort_order, typed_values, skipped_columns)` from a recorded audit snapshot
/// against the table's *current* schema, tolerating dropped or type-changed columns.
fn extract_audit_row_values(
    schema: &TableSchema,
    snapshot_map: &serde_json::Map<String, serde_json::Value>,
) -> (Option<RowId>, f64, BTreeMap<String, CellValue>, Vec<String>) {
    let parent_id = snapshot_map.get("parent_id").and_then(|v| v.as_i64());
    let sort_order = snapshot_map
        .get("sort_order")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);

    let mut typed = BTreeMap::new();
    let mut skipped = Vec::new();

    for (key, raw_val) in snapshot_map {
        if matches!(
            key.as_str(),
            "id" | "parent_id" | "sort_order" | "row_version" | "created_at" | "updated_at"
        ) {
            continue;
        }
        let Some(col) = schema.column_by_name(key) else {
            skipped.push(key.clone());
            continue;
        };
        if col.is_virtual() {
            continue;
        }
        // Allow historical SingleSelect / MultiSelect values even if a choice option was later removed.
        let mut lenient_col = col.clone();
        if matches!(col.col_type, ColType::SingleSelect | ColType::MultiSelect) {
            lenient_col.options.choices.clear();
        }
        match CellValue::from_json_for_column(&lenient_col, raw_val) {
            Ok(cell) => {
                typed.insert(col.name.clone(), cell);
            }
            Err(_) => {
                skipped.push(key.clone());
            }
        }
    }

    skipped.sort();
    (parent_id, sort_order, typed, skipped)
}

fn build_select_list(schema: &TableSchema) -> Result<String> {
    let mut cols = vec![
        "id".to_string(),
        "parent_id".to_string(),
        "sort_order".to_string(),
        "row_version".to_string(),
        "created_at".to_string(),
        "updated_at".to_string(),
    ];
    for col in &schema.columns {
        if !col.is_virtual() {
            cols.push(quote_ident(&col.name)?);
        }
    }
    Ok(cols.join(", "))
}

fn push_cell_bind(
    qb: &mut QueryBuilder<'_, Postgres>,
    col: &ColumnSchema,
    val: CellValue,
) -> Result<()> {
    match (col.col_type, val) {
        (ColType::Text | ColType::Url | ColType::SingleSelect, CellValue::Null) => {
            qb.push_bind(None::<String>);
        }
        (ColType::Text | ColType::Url | ColType::SingleSelect, CellValue::Text(s)) => {
            qb.push_bind(Some(s));
        }
        (ColType::Number, CellValue::Null) => {
            qb.push_bind(None::<f64>);
        }
        (ColType::Number, CellValue::Number(n)) => {
            qb.push_bind(Some(n));
        }
        (ColType::Number, CellValue::Integer(i)) => {
            qb.push_bind(Some(i as f64));
        }
        (ColType::Integer | ColType::Reference, CellValue::Null) => {
            qb.push_bind(None::<i64>);
        }
        (ColType::Integer | ColType::Reference, CellValue::Integer(i)) => {
            qb.push_bind(Some(i));
        }
        (ColType::Boolean, CellValue::Null) => {
            qb.push_bind(None::<bool>);
        }
        (ColType::Boolean, CellValue::Boolean(b)) => {
            qb.push_bind(Some(b));
        }
        (ColType::Date, CellValue::Null) => {
            qb.push_bind(None::<NaiveDate>);
        }
        (ColType::Date, CellValue::Date(d)) => {
            qb.push_bind(Some(d));
        }
        (ColType::MultiSelect, CellValue::Null) => {
            qb.push_bind(None::<Vec<String>>);
        }
        (ColType::MultiSelect, CellValue::MultiSelect(items)) => {
            qb.push_bind(Some(items));
        }
        (ColType::Attachment, CellValue::Null) => {
            qb.push_bind(None::<sqlx::types::Json<Vec<crate::model::AttachmentItem>>>);
        }
        (ColType::Attachment, CellValue::Attachments(items)) => {
            crate::model::validate_attachments(&col.name, &items)?;
            qb.push_bind(Some(sqlx::types::Json(items)));
        }
        (ColType::Formula, _) => {
            return Err(CoreError::InvalidValue {
                column: col.name.clone(),
                expected: "writable column".to_string(),
                detail: "formula columns are read-only".to_string(),
            });
        }
        (ColType::CreatedAt | ColType::UpdatedAt, _) => {
            return Err(CoreError::InvalidValue {
                column: col.name.clone(),
                expected: "writable column".to_string(),
                detail: "system timestamp columns are read-only".to_string(),
            });
        }
        (_, other) => {
            return Err(CoreError::InvalidValue {
                column: col.name.clone(),
                expected: col.col_type.as_str().to_string(),
                detail: format!("incompatible value `{}`", other.display_string()),
            });
        }
    }
    Ok(())
}

fn decode_row(pg_row: &PgRow, schema: &TableSchema) -> Result<RowData> {
    let created_at = pg_row.try_get::<DateTime<Utc>, _>("created_at")?;
    let updated_at = pg_row.try_get::<DateTime<Utc>, _>("updated_at")?;
    let mut values = BTreeMap::new();
    for col in &schema.columns {
        if col.is_formula {
            continue;
        }
        let val = match col.col_type {
            ColType::Text | ColType::Url | ColType::SingleSelect => pg_row
                .try_get::<Option<String>, _>(col.name.as_str())?
                .map(CellValue::Text)
                .unwrap_or(CellValue::Null),
            ColType::Number => pg_row
                .try_get::<Option<f64>, _>(col.name.as_str())?
                .map(CellValue::Number)
                .unwrap_or(CellValue::Null),
            ColType::Integer | ColType::Reference => pg_row
                .try_get::<Option<i64>, _>(col.name.as_str())?
                .map(CellValue::Integer)
                .unwrap_or(CellValue::Null),
            ColType::Boolean => pg_row
                .try_get::<Option<bool>, _>(col.name.as_str())?
                .map(CellValue::Boolean)
                .unwrap_or(CellValue::Null),
            ColType::Date => pg_row
                .try_get::<Option<NaiveDate>, _>(col.name.as_str())?
                .map(CellValue::Date)
                .unwrap_or(CellValue::Null),
            ColType::CreatedAt => CellValue::Timestamp(created_at),
            ColType::UpdatedAt => CellValue::Timestamp(updated_at),
            ColType::MultiSelect => pg_row
                .try_get::<Option<Vec<String>>, _>(col.name.as_str())?
                .map(CellValue::MultiSelect)
                .unwrap_or(CellValue::Null),
            ColType::Attachment => pg_row
                .try_get::<Option<sqlx::types::Json<Vec<crate::model::AttachmentItem>>>, _>(
                    col.name.as_str(),
                )?
                .map(|j| CellValue::Attachments(j.0))
                .unwrap_or(CellValue::Null),
            ColType::Formula => CellValue::Null,
        };
        values.insert(col.name.clone(), val);
    }

    Ok(RowData {
        id: pg_row.try_get("id")?,
        parent_id: pg_row.try_get("parent_id")?,
        sort_order: pg_row.try_get("sort_order")?,
        row_version: pg_row.try_get("row_version")?,
        values,
        created_at,
        updated_at,
    })
}

fn decode_view_row(pg_row: &PgRow) -> Result<ViewDef> {
    let view_type_str: String = pg_row.try_get("view_type")?;
    let config_val: serde_json::Value = pg_row.try_get("config_json")?;
    let config: ViewConfig = serde_json::from_value(config_val)?;
    Ok(ViewDef {
        id: pg_row.try_get("id")?,
        table_id: pg_row.try_get("table_id")?,
        name: pg_row.try_get("name")?,
        view_type: ViewType::parse(&view_type_str)?,
        config,
        position: pg_row.try_get("position")?,
    })
}

fn cell_as_opt_text(v: &CellValue) -> Option<String> {
    match v {
        CellValue::Text(s) => Some(s.clone()),
        _ => None,
    }
}

fn cell_as_opt_int(v: &CellValue) -> Option<i64> {
    match v {
        CellValue::Integer(i) => Some(*i),
        _ => None,
    }
}

fn cell_as_opt_num(v: &CellValue) -> Option<f64> {
    match v {
        CellValue::Number(n) => Some(*n),
        CellValue::Integer(i) => Some(*i as f64),
        _ => None,
    }
}

fn cell_as_opt_date(v: &CellValue) -> Option<NaiveDate> {
    match v {
        CellValue::Date(d) => Some(*d),
        _ => None,
    }
}

impl crate::store::ChangeSubscriber for PgStore {
    fn subscribe_changes(
        &self,
    ) -> Result<Option<tokio::sync::mpsc::Receiver<crate::realtime::RealtimeEvent>>> {
        Ok(Some(crate::realtime::spawn_change_listener(
            self.database_url.clone(),
        )))
    }
}

#[async_trait::async_trait]
impl crate::store::WorkspaceStore for PgStore {
    fn kind(&self) -> crate::store::StoreKind {
        crate::store::StoreKind::Postgres
    }

    fn connection_uri(&self) -> Option<&str> {
        Some(self.database_url())
    }

    fn audit_context(&self) -> &AuditContext {
        PgStore::audit_context(self)
    }

    async fn create_table(&self, def: &NewTableDef) -> Result<TableSchema> {
        PgStore::create_table(self, def).await
    }

    async fn list_tables(&self) -> Result<Vec<TableSummary>> {
        PgStore::list_tables(self).await
    }

    async fn load_table_schema(&self, table_name: &str) -> Result<TableSchema> {
        PgStore::load_table_schema(self, table_name).await
    }

    async fn load_table_snapshot(&self, table_name: &str) -> Result<TableSnapshot> {
        PgStore::load_table_snapshot(self, table_name).await
    }

    async fn add_column(&self, table_name: &str, def: &NewColumnDef) -> Result<ColumnSchema> {
        PgStore::add_column(self, table_name, def).await
    }

    async fn update_column(
        &self,
        table_name: &str,
        col_name: &str,
        patch: &ColumnUpdatePatch,
    ) -> Result<ColumnSchema> {
        PgStore::update_column(self, table_name, col_name, patch).await
    }

    async fn drop_column(&self, table_name: &str, col_name: &str) -> Result<()> {
        PgStore::drop_column(self, table_name, col_name).await
    }

    async fn drop_table(&self, table_name: &str) -> Result<()> {
        PgStore::drop_table(self, table_name).await
    }

    async fn update_table_meta(
        &self,
        table_name: &str,
        display_name: &str,
        tree_enabled: bool,
    ) -> Result<()> {
        PgStore::update_table_meta(self, table_name, display_name, tree_enabled).await
    }

    async fn upsert_formula_column(
        &self,
        table_name: &str,
        col_name: &str,
        display_name: &str,
        formula_expr: &str,
        unit: Option<String>,
    ) -> Result<ColumnSchema> {
        PgStore::upsert_formula_column(self, table_name, col_name, display_name, formula_expr, unit)
            .await
    }

    async fn delete_formula_column(&self, table_name: &str, col_name: &str) -> Result<bool> {
        PgStore::delete_formula_column(self, table_name, col_name).await
    }

    async fn create_row(
        &self,
        schema: &TableSchema,
        values: &BTreeMap<String, CellValue>,
        parent_id: Option<RowId>,
        sort_order: f64,
    ) -> Result<RowData> {
        PgStore::create_row(self, schema, values, parent_id, sort_order).await
    }

    async fn update_row(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        patch: &BTreeMap<String, CellValue>,
        expected_row_version: i64,
    ) -> Result<RowData> {
        PgStore::update_row(self, schema, row_id, patch, expected_row_version).await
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
        PgStore::adjust_numeric(self, schema, row_id, column_name, delta, min_value, max_value)
            .await
    }

    async fn move_node(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        new_sort_order: f64,
    ) -> Result<RowData> {
        PgStore::move_node(self, schema, row_id, new_parent_id, new_sort_order).await
    }

    async fn move_node_with_rebalance(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        new_sort_order: f64,
        sibling_rebalance: &[(RowId, f64)],
    ) -> Result<RowData> {
        PgStore::move_node_with_rebalance(
            self,
            schema,
            row_id,
            new_parent_id,
            new_sort_order,
            sibling_rebalance,
        )
        .await
    }

    async fn delete_row(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        policy: ChildDeletePolicy,
    ) -> Result<u64> {
        PgStore::delete_row(self, schema, row_id, policy).await
    }

    async fn fetch_row_by_id(
        &self,
        schema: &TableSchema,
        row_id: RowId,
    ) -> Result<Option<RowData>> {
        PgStore::fetch_row_by_id(self, schema, row_id).await
    }

    async fn fetch_rows_by_ids(
        &self,
        schema: &TableSchema,
        row_ids: &[RowId],
    ) -> Result<Vec<RowData>> {
        PgStore::fetch_rows_by_ids(self, schema, row_ids).await
    }

    async fn query_subtree_ids(
        &self,
        table_name: &str,
        root_id: Option<RowId>,
        max_depth: Option<u32>,
    ) -> Result<Vec<(RowId, u32)>> {
        PgStore::query_subtree_ids(self, table_name, root_id, max_depth).await
    }

    async fn restore_rows(
        &self,
        schema: &TableSchema,
        rows: &[RowData],
        reparented_children: &[(RowId, Option<RowId>, Option<RowId>)],
    ) -> Result<Vec<RowData>> {
        PgStore::restore_rows(self, schema, rows, reparented_children).await
    }

    async fn batch_write_rows(
        &self,
        table_name: &str,
        ops: &[BatchRowOp],
        audit_override: Option<&AuditContext>,
    ) -> Result<BatchWriteResult> {
        PgStore::batch_write_rows(self, table_name, ops, audit_override).await
    }

    async fn import_rows_atomic(
        &self,
        schema: &TableSchema,
        plan: &ImportCommitPlan,
        audit_override: Option<&AuditContext>,
    ) -> Result<ImportCommitResult> {
        PgStore::import_rows_atomic(self, schema, plan, audit_override).await
    }

    async fn delete_rows_by_ids(
        &self,
        schema: &TableSchema,
        root_ids: &[RowId],
        policy: ChildDeletePolicy,
        audit_override: Option<&AuditContext>,
    ) -> Result<u64> {
        PgStore::delete_rows_by_ids(self, schema, root_ids, policy, audit_override).await
    }

    async fn paste_rows_atomic(
        &self,
        schema: &TableSchema,
        plan: &PasteCommitPlan,
        audit_override: Option<&AuditContext>,
    ) -> Result<PasteCommitResult> {
        PgStore::paste_rows_atomic(self, schema, plan, audit_override).await
    }

    async fn apply_paste_undo_redo_atomic(
        &self,
        schema: &TableSchema,
        updates: &[(RowId, BTreeMap<String, CellValue>)],
        delete_ids: &[RowId],
        restore_rows: &[RowData],
        audit_override: Option<&AuditContext>,
    ) -> Result<PasteUndoRedoResult> {
        PgStore::apply_paste_undo_redo_atomic(
            self,
            schema,
            updates,
            delete_ids,
            restore_rows,
            audit_override,
        )
        .await
    }

    async fn list_views(&self, table_name: &str) -> Result<Vec<ViewDef>> {
        PgStore::list_views(self, table_name).await
    }

    async fn get_view(&self, view_id: i64) -> Result<ViewDef> {
        PgStore::get_view(self, view_id).await
    }

    async fn create_view(
        &self,
        table_name: &str,
        name: &str,
        view_type: ViewType,
        config: &ViewConfig,
    ) -> Result<ViewDef> {
        PgStore::create_view(self, table_name, name, view_type, config).await
    }

    async fn update_view(
        &self,
        view_id: i64,
        name: Option<&str>,
        view_type: Option<ViewType>,
        config: Option<&ViewConfig>,
    ) -> Result<ViewDef> {
        PgStore::update_view(self, view_id, name, view_type, config).await
    }

    async fn delete_view(&self, view_id: i64) -> Result<()> {
        PgStore::delete_view(self, view_id).await
    }

    async fn save_page_layout(
        &self,
        name: &str,
        dock_state_json: &serde_json::Value,
    ) -> Result<PageLayout> {
        PgStore::save_page_layout(self, name, dock_state_json).await
    }

    async fn load_page_layout(&self, name: &str) -> Result<Option<PageLayout>> {
        PgStore::load_page_layout(self, name).await
    }

    async fn list_widget_links(&self, page_id: i64) -> Result<Vec<WidgetLink>> {
        PgStore::list_widget_links(self, page_id).await
    }

    async fn replace_widget_links(
        &self,
        page_id: i64,
        links: &[WidgetLink],
    ) -> Result<Vec<WidgetLink>> {
        PgStore::replace_widget_links(self, page_id, links).await
    }

    async fn list_row_history(
        &self,
        table_name: &str,
        row_id: RowId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<RowAuditEntry>> {
        PgStore::list_row_history(self, table_name, row_id, limit, offset).await
    }

    async fn list_table_recent_audit(
        &self,
        table_name: &str,
        actor_filter: Option<ActorSource>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<RowAuditEntry>> {
        PgStore::list_table_recent_audit(self, table_name, actor_filter, limit, offset).await
    }

    async fn get_audit_entry(&self, audit_id: i64) -> Result<Option<RowAuditEntry>> {
        PgStore::get_audit_entry(self, audit_id).await
    }

    async fn rollback_row_to_audit(
        &self,
        audit_id: i64,
        detail: Option<&str>,
    ) -> Result<RollbackResult> {
        PgStore::rollback_row_to_audit(self, audit_id, detail).await
    }

    async fn seed_sample_tables(&self) -> Result<Vec<String>> {
        PgStore::seed_sample_tables(self).await
    }

    async fn seed_stress_table(&self, table_name: &str, total_rows: usize) -> Result<usize> {
        PgStore::seed_stress_table(self, table_name, total_rows).await
    }
}

/// Build a PostgreSQL `ALTER COLUMN ... TYPE ... USING <expr>` expression that safely converts
/// existing values and turns any unparseable or out-of-range values into `NULL` (aligned with
/// SQLite `CellValue::parse_from_input(...).unwrap_or(CellValue::Null)` and the UI notice).
///
/// Uses nested `CASE WHEN` guards around casts (`::INT`, `::NUMERIC`, `::BIGINT`, `::DOUBLE PRECISION`,
/// `::DATE`) because PostgreSQL does not guarantee left-to-right short-circuiting of `AND` inside a
/// single `WHEN` predicate.
fn build_column_type_using_expr(cur_type: ColType, next_type: ColType, qcol: &str) -> String {
    match (cur_type, next_type) {
        (ColType::Attachment, ColType::Text) => {
            format!(
                "CASE WHEN {qcol} IS NULL THEN NULL \
                 ELSE (SELECT string_agg(elem->>'filename', ', ') \
                 FROM jsonb_array_elements({qcol}) AS elem) END"
            )
        }
        (ColType::MultiSelect, ColType::Text | ColType::Url | ColType::SingleSelect) => {
            format!("array_to_string({qcol}, ', ')")
        }
        (_, ColType::Text | ColType::Url | ColType::SingleSelect) => {
            format!("{qcol}::TEXT")
        }
        (ColType::Number, ColType::Integer | ColType::Reference) => {
            format!(
                "CASE WHEN {qcol} IS NOT NULL AND {qcol} = {qcol} \
                 AND {qcol} >= -9223372036854775808.0::DOUBLE PRECISION \
                 AND {qcol} < 9223372036854775808.0::DOUBLE PRECISION THEN \
                   CASE WHEN ROUND({qcol}::NUMERIC) BETWEEN -9223372036854775808 AND 9223372036854775807 \
                   THEN ROUND({qcol}::NUMERIC)::BIGINT ELSE NULL END \
                 ELSE NULL END"
            )
        }
        (ColType::Boolean, ColType::Integer | ColType::Reference) => {
            format!(
                "CASE WHEN {qcol} IS NULL THEN NULL \
                 WHEN {qcol} THEN 1::BIGINT ELSE 0::BIGINT END"
            )
        }
        (
            ColType::Date | ColType::MultiSelect | ColType::Attachment,
            ColType::Integer | ColType::Reference,
        ) => "NULL::BIGINT".to_string(),
        (_, ColType::Integer | ColType::Reference) => {
            format!(
                "CASE WHEN {qcol} IS NOT NULL \
                 AND regexp_replace(trim({qcol}::TEXT), '^#', '') ~ '^[+-]?[0-9]+$' THEN \
                   CASE WHEN regexp_replace(trim({qcol}::TEXT), '^#', '')::NUMERIC \
                        BETWEEN -9223372036854775808 AND 9223372036854775807 \
                   THEN regexp_replace(trim({qcol}::TEXT), '^#', '')::BIGINT ELSE NULL END \
                 ELSE NULL END"
            )
        }
        (ColType::Integer | ColType::Reference, ColType::Number) => {
            format!("{qcol}::DOUBLE PRECISION")
        }
        (ColType::Boolean, ColType::Number) => {
            format!(
                "CASE WHEN {qcol} IS NULL THEN NULL \
                 WHEN {qcol} THEN 1.0::DOUBLE PRECISION ELSE 0.0::DOUBLE PRECISION END"
            )
        }
        (ColType::Date | ColType::MultiSelect | ColType::Attachment, ColType::Number) => {
            "NULL::DOUBLE PRECISION".to_string()
        }
        (_, ColType::Number) => {
            format!(
                "CASE WHEN {qcol} IS NOT NULL \
                 AND trim({qcol}::TEXT) ~ '^[+-]?([0-9]+(\\.[0-9]*)?|\\.[0-9]+)([eE][+-]?[0-9]{{1,4}})?$' THEN \
                   CASE WHEN trim({qcol}::TEXT)::NUMERIC BETWEEN -1e307 AND 1e307 \
                   THEN trim({qcol}::TEXT)::DOUBLE PRECISION ELSE NULL END \
                 ELSE NULL END"
            )
        }
        (ColType::Integer | ColType::Number | ColType::Reference, ColType::Boolean) => {
            format!("CASE WHEN {qcol} IS NULL THEN NULL ELSE ({qcol} <> 0) END")
        }
        (_, ColType::Boolean) => {
            format!(
                "CASE WHEN {qcol} IS NULL OR trim({qcol}::TEXT) = '' THEN NULL \
                 WHEN lower(trim({qcol}::TEXT)) IN ('true', 't', '1', 'yes', 'y', 'on') THEN TRUE \
                 WHEN lower(trim({qcol}::TEXT)) IN ('false', 'f', '0', 'no', 'n', 'off') THEN FALSE \
                 ELSE NULL END"
            )
        }
        (
            ColType::Number
            | ColType::Integer
            | ColType::Boolean
            | ColType::Reference
            | ColType::MultiSelect
            | ColType::Attachment,
            ColType::Date,
        ) => "NULL::DATE".to_string(),
        (_, ColType::Date) => {
            format!(
                "CASE WHEN {qcol} IS NOT NULL \
                 AND trim({qcol}::TEXT) ~ '^[0-9]{{4}}-(0[1-9]|1[0-2])-(0[1-9]|[12][0-9]|3[01])$' THEN \
                   CASE WHEN substr(trim({qcol}::TEXT), 1, 4)::INT >= 1 AND (\
                     substr(trim({qcol}::TEXT), 6, 2)::INT IN (1, 3, 5, 7, 8, 10, 12) \
                     OR (substr(trim({qcol}::TEXT), 6, 2)::INT IN (4, 6, 9, 11) \
                         AND substr(trim({qcol}::TEXT), 9, 2)::INT <= 30) \
                     OR (substr(trim({qcol}::TEXT), 6, 2)::INT = 2 AND (\
                         substr(trim({qcol}::TEXT), 9, 2)::INT <= 28 \
                         OR (substr(trim({qcol}::TEXT), 9, 2)::INT = 29 AND (\
                             (substr(trim({qcol}::TEXT), 1, 4)::INT % 4 = 0 \
                              AND substr(trim({qcol}::TEXT), 1, 4)::INT % 100 <> 0) \
                             OR substr(trim({qcol}::TEXT), 1, 4)::INT % 400 = 0))\
                       ))\
                   ) THEN trim({qcol}::TEXT)::DATE ELSE NULL END \
                 ELSE NULL END"
            )
        }
        (_, ColType::MultiSelect) => {
            format!(
                "CASE WHEN {qcol} IS NULL OR trim({qcol}::TEXT) = '' \
                 THEN ARRAY[]::TEXT[] ELSE string_to_array({qcol}::TEXT, ',') END"
            )
        }
        (_, ColType::Attachment | ColType::Formula | ColType::CreatedAt | ColType::UpdatedAt) => {
            unreachable!()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn using_expr_non_text_to_date_is_null_date() {
        for ty in [
            ColType::Number,
            ColType::Integer,
            ColType::Boolean,
            ColType::Reference,
            ColType::MultiSelect,
        ] {
            assert_eq!(
                build_column_type_using_expr(ty, ColType::Date, "\"estimate_hours\""),
                "NULL::DATE"
            );
        }
    }

    #[test]
    fn using_expr_text_to_date_validates_calendar_with_nested_case() {
        let expr = build_column_type_using_expr(ColType::Text, ColType::Date, "\"due\"");
        assert!(expr.contains("^[0-9]{4}-(0[1-9]|1[0-2])-(0[1-9]|[12][0-9]|3[01])$"));
        assert!(expr.contains("::DATE ELSE NULL END"));
        assert!(expr.contains("% 400 = 0"));
    }

    #[test]
    fn using_expr_text_to_integer_and_number_guard_casts_with_case() {
        let int_expr = build_column_type_using_expr(ColType::Text, ColType::Integer, "\"qty\"");
        assert!(int_expr.contains("^[+-]?[0-9]+$"));
        assert!(int_expr.contains("-9223372036854775808 AND 9223372036854775807"));
        assert!(int_expr.contains("ELSE NULL END"));

        let num_expr = build_column_type_using_expr(ColType::Text, ColType::Number, "\"price\"");
        assert!(num_expr.contains("BETWEEN -1e307 AND 1e307"));
        assert!(num_expr.contains("::DOUBLE PRECISION ELSE NULL END"));
    }
}
