---
name: teabloom-data-migration
description: Import CSV, Markdown tables, JSON exports, or Grist/spreadsheet datasets into Teabloom with type inference, tree hierarchy mapping, and atomic transactional batch writes.
---

# Teabloom Data Migration

Use this skill when importing external tabular or hierarchical data (CSV, TSV, Markdown tables, JSON, Grist/Airtable/Notion exports) into Teabloom.

## Workflow

1. **Inspect destination & source**
   - Call `list_tables` (and `describe_table` if importing into an existing table) to check target table names, column types, and `single_select` / `multi_select` allowed choices.
   - Sample the source data to infer:
     - Clean snake_case column identifiers (`[a-z][a-z0-9_]*`), avoiding reserved names (`id`, `parent_id`, `sort_order`, `row_version`, `created_at`, `updated_at`).
     - Column types: `integer` vs `number`, `boolean`, `date` (normalize to `YYYY-MM-DD`), `single_select` / `multi_select` (collect distinct values and assign clean colors), or `reference` (map foreign keys to target row IDs first).
     - Whether the source encodes a hierarchy (parent column, indented outline, or path like `A/B/C`).

2. **Prepare schema first**
   - For a new table, call `create_table` with inferred physical columns (omit formula columns during initial load or add them afterward via `upsert_formula_column`).
   - For an existing table, if source rows contain new select choices, extend choices first with `update_column` so strict validation does not reject rows.
   - Never pass formula columns inside `values` of row mutations.

3. **Import atomically in batches (`batch_write_rows`)**
   - `batch_write_rows` executes **1 to 200 operations** in a single PostgreSQL transaction sharing one `batch_id` (if any row fails validation, the whole batch rolls back cleanly).
   - For hierarchical imports:
     - Sort rows topologically (parents before children).
     - Assign each created row a deterministic `client_ref` (e.g. `"row_1"`, `"cat_ops"`) and link children via `parent_ref` within the same batch.
     - If total rows exceed 200, chunk into batches of `<= 200` and use returned `row_id` mappings from earlier batches as `parent_id` for subsequent batches.
   - Preserve explicit source order using `sort_order` (`1000.0`, `2000.0`, ...).

4. **Add derived formulas & views**
   - After data loads cleanly, attach computed rollups with `upsert_formula_column` and helpful views with `create_view`.

5. **Verify import**
   - Query the table with `query_rows` (`columns` limited to key columns, `omit_nulls: true`, `limit: 20`) or `get_tree` (`max_depth: 2`) to verify `total_count`, parent nesting, and formula outputs.
   - Report total rows imported, batches used (with `batch_id`), any normalized values, and remind the user that individual rows can be rolled back anytime from the Teabloom desktop Detail Panel → History tab.

## Safety Rules

- Never overwrite or drop an existing table (`drop_table`) without explicit user confirmation.
- Normalize dates to `YYYY-MM-DD` and strip currency symbols/commas from numbers before calling `batch_write_rows`.
- Keep each `batch_write_rows` call to `<= 200` ops.

## Example (`batch_write_rows` with `client_ref` / `parent_ref`)

```json
{
  "table": "inventory",
  "ops": [
    {
      "op": "create",
      "client_ref": "cat_tea",
      "sort_order": 1000,
      "values": { "name": "Oolong Tea", "category": "Tea", "stock": 0 }
    },
    {
      "op": "create",
      "client_ref": "sku_tieguanyin",
      "parent_ref": "cat_tea",
      "sort_order": 1000,
      "values": { "name": "Tieguanyin 250g", "category": "Tea", "stock": 24, "unit_cost": 18.5 }
    }
  ]
}
```
