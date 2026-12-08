---
name: teabloom-schema-modeling
description: Design and evolve Teabloom PostgreSQL tables, column types, reference links, and saved views from natural-language requirements via Teabloom MCP.
---

# Teabloom Schema Modeling

Use this skill when designing a new table, restructuring columns, setting up `reference` relationships between tables, or configuring saved views in Teabloom.

## Workflow

1. **Inspect existing workspace first**
   - Call `list_tables` to see existing tables and avoid naming collisions or duplicate concepts.
   - If modifying an existing table or adding a `reference` column, call `describe_table` on both the source and target tables first.

2. **Choose table layout (`tree_enabled`)**
   - Set `tree_enabled: true` when rows naturally nest (tasks/subtasks, categories/subcategories, WBS/OKRs, BOM hierarchies).
   - Set `tree_enabled: false` for flat registries (suppliers, contacts, transactions, SKU catalogs).
   - You can toggle this later with `update_table_meta`.

3. **Design clean identifiers and column types**
   - Table and column `name` must match `[a-z][a-z0-9_]*` and avoid reserved system columns (`id`, `parent_id`, `sort_order`, `row_version`, `created_at`, `updated_at`).
   - Supported `col_type` values:
     - `text`: titles, notes, SKUs, URLs
     - `integer` / `number`: counts, prices, weights; add `unit` (e.g. `"%"`, `"¥"`, `"h"`) and `stepper: true` for interactive +/- inventory or counter cells
     - `boolean`: completion checkboxes, active flags
     - `date`: `YYYY-MM-DD` strings (supports `gt`/`gte`/`lt`/`lte` range filtering)
     - `single_select` / `multi_select`: provide structured `choices` with quiet palette colors (`"slate"`, `"blue"`, `"green"`, `"amber"`, `"red"`, `"purple"`)
     - `reference`: point `ref_table` at an existing table (and optional `ref_display_col`) — create target lookup tables **before** referencing tables
     - `formula`: create with `upsert_formula_column` after physical columns exist

4. **Create or evolve schema safely**
   - New table: `create_table` with `primary_column_name` pointing to the human-readable title column.
   - Evolve columns: `add_column` for new physical columns, `update_column` for renaming `display_name`, adding/reordering `choices`, changing `unit`/`stepper`/`width_px`, or safe type conversion.
   - **Destructive guard**: Always confirm with the user before calling `drop_column` or `drop_table` (which requires `confirm: true` and permanently deletes data and audit history for that table).

5. **Add practical saved views**
   - Call `list_views` first so you don't duplicate existing views.
   - Use `create_view` (`view_type`: `"tree_grid"` or `"grid"`) with `config` (`filter_query`, `sort`, `hidden_columns`, `column_order`) to give the user ready-made perspectives (e.g., "Active Items", "By Due Date", "Flat Summary").

6. **Verify**
   - Call `describe_table` and `list_views` after applying changes and summarize the final schema concisely.

## Example

Designing a hierarchical project tracker linked to a flat `owners` table:

1. `create_table` for `owners` (`tree_enabled: false`, columns: `name` (`text`), `team` (`single_select` with `blue`/`green`/`purple` choices), `active` (`boolean`)).
2. `create_table` for `milestones` (`tree_enabled: true`, `primary_column_name: "title"`):
   - `title` (`text`), `status` (`single_select`: `Todo`/`slate`, `In Progress`/`blue`, `Blocked`/`red`, `Done`/`green`)
   - `owner_id` (`reference`, `ref_table: "owners"`, `ref_display_col: "name"`)
   - `estimate_hours` (`number`, `unit: "h"`, `stepper: true`)
   - `due_date` (`date`)
3. `create_view` on `milestones`: name `"Due Soon"`, `view_type: "grid"`, `config: { "sort": { "column": "due_date", "direction": "asc" } }`.
