---
name: teabloom-ops-digest
description: Generate concise operational digests, overdue task alerts, low-stock reports, and recent-change audits from Teabloom with token-efficient column projection and structured filters.
---

# Teabloom Ops Digest

Use this skill for daily/weekly standups, overdue task sweeps, low-stock inventory checks, or reviewing recent changes across Teabloom tables.

## Token-Efficiency Rules

Always minimize payload size when reading tables:
1. Call `list_tables` first (skip tables irrelevant to the digest).
2. Call `describe_table` once per relevant table to confirm exact column names and types (unknown filter or projection column names return an error).
3. Always pass **`columns`** (only the fields needed for the digest) and **`omit_nulls: true`** on `query_rows` and `get_tree`.
4. Omit formula columns from `columns` when you don't need them — Teabloom automatically skips QuickJS evaluation when no formula column is requested.
5. Push filtering and sorting into `query_rows` `filters` + `sort` instead of fetching full tables:
   - Exact match / exclusion: `{"status": {"eq": "Todo"}}`, `{"status": {"ne": "Done"}}`
   - Set membership: `{"status": {"in": ["Todo", "In Progress", "Blocked"]}}`, `{"status": {"not_in": ["Done", "Archived"]}}`
   - Null checks: `{"due_date": {"is_null": false}}`
   - Numeric & `YYYY-MM-DD` date ranges: `{"due_date": {"lt": "2026-12-08"}}`, `{"stock": {"lte": 10}}`
   - Substring / prefix: `{"title": {"contains": "urgent"}}`, `{"sku": {"starts_with": "TEA-"}}`
   - Saved views: pass `view_id` (from `list_views`) to reuse an existing view's filter, sort, and visible columns.

## Workflow

1. **Discover tables & schemas**
   - `list_tables` → identify active work/ops tables (e.g. `todos`, `inventory`, `orders`).
   - `describe_table` on each target table.

2. **Run focused projected queries**
   - **Overdue / Due Soon tasks**:
     ```json
     {
       "table": "todos",
       "filters": {
         "status": { "not_in": ["Done"] },
         "due_date": { "lte": "2026-12-15" }
       },
       "sort": { "column": "due_date", "direction": "asc" },
       "columns": ["title", "status", "priority", "due_date"],
       "omit_nulls": true,
       "limit": 50
     }
     ```
   - **Low-stock inventory**:
     ```json
     {
       "table": "inventory",
       "filters": { "stock": { "lte": 10 } },
       "sort": { "column": "stock", "direction": "asc" },
       "columns": ["name", "stock", "reorder_point", "supplier_id"],
       "omit_nulls": true,
       "limit": 50
     }
     ```
   - **Hierarchical rollup check**: call `get_tree` with `max_depth: 1` (roots + top-level rollups), `columns: ["title", "status", "progress"]`, `omit_nulls: true`.
   - **Recent change audit (optional)**: call `list_row_history` with `table`, optional `actor_source` (`"mcp"` | `"desktop"` | `"rollback"` | `"external"`), and `limit: 20` to summarize what changed recently.

3. **Deliver an actionable digest**
   - Group findings by urgency (**Blocked / Overdue**, **Due Soon / Low Stock**, **Recent Activity**).
   - Reference concrete row IDs (`#42`) so the user can jump directly to them in Teabloom or ask for targeted follow-up edits.
   - Keep this workflow read-only unless the user explicitly asks to update rows or adjust stock (for stock changes, use `adjust_numeric` with `min_value: 0` or `batch_write_rows`).
