---
name: teabloom-formula-authoring
description: Author, verify, and debug sandboxed QuickJS formula columns in Teabloom, including bottom-up tree rollups (children), parent inheritance, and cross-table ref() lookups.
---

# Teabloom Formula Authoring

Use this skill when creating or updating calculated columns (`upsert_formula_column`) or diagnosing formula errors (`#ERR`, `#CYCLE`, `#REF`, `#TIMEOUT`) in Teabloom.

## Runtime Contract (QuickJS Sandbox)

Every formula runs inside a sandboxed QuickJS worker with strict limits (**50 ms** per cell, **2 s** per batch, **256 KB** stack, **32 MB** heap) and no I/O or network globals.

### Available Parameters

Formulas receive five arguments and can be either a single JS expression or a statement block with `return`:
- `row`: object of current row's physical and earlier formula column values (e.g. `row.price`, `row.status`).
- `children`: array of direct child row objects (already evaluated bottom-up, so a parent formula can safely read `children.map(c => c.my_rollup_col)`).
- `parent`: direct parent row object or `null` for top-level rows (excludes tree-aggregating columns using `children` or `descendants`).
- `ref(colName)`: resolves a `reference` column on the current row to the referenced target row object, or `null` if unset/dangling (e.g. `ref("supplier_id")?.lead_days`).
- `descendants`: read-only preorder DFS array of **all** subtree descendant row objects (never includes `row` itself; `[]` for leaves or non-tree tables), ordered deterministically by `(sort_order, id)`. Each element includes read-only tree metadata:
  - `d._depth`: relative depth from `row` (`1` for direct children, `2` for grandchildren, etc.).
  - `d._is_leaf`: `true` if the descendant has no children.
  - Guardrails: depth > `64` or more than `10,000` descendants for a single row returns `#ERR` and advises switching to level-by-level `children` rollup.

### Built-in Helper Functions

All three formula modes (virtual formula columns, `default_formula`, and `trigger_formula`) run on the single unified QuickJS `FormulaEngine` and share the same preloaded helper library:

- **Aggregation & Math**:
  - `sum(arr)` — sums finite numbers in an array (`0` if empty/non-array)
  - `count(arr)` — counts non-null/non-undefined items
  - `avg(arr)` — arithmetic mean of finite numbers (`0` if none)
  - `min(arr | ...nums)` / `max(arr | ...nums)` — minimum/maximum finite number from an array or variadic arguments (`null` if none)
  - `round(n, digits)` — rounds `n` to `0..=10` decimal places (`null` if non-number)
  - `floor(n)` / `ceil(n)` / `abs(n)` — null-safe math helpers (`null` if non-finite)
  - `clamp(v, lo, hi)` — clamps `v` to `[lo, hi]` (throws if `lo > hi`)
- **Strings**:
  - `concat(...vals)` — joins non-null/non-undefined values as a string
  - `upper(s)` / `lower(s)` / `trim(s)` — null-safe string helpers (`""` for `null`/`undefined`)
- **Dates & Clock** (backed by per-job injected `FormulaClock`, never ambient mutable state):
  - `today()` — local calendar date `"YYYY-MM-DD"`
  - `now()` — local RFC 3339 timestamp string
  - `addDays(date, days)` — adds integer days to `"YYYY-MM-DD"` (standard JS replacement; do **not** write `today() + 7`)
  - `dateAdd(date, amount, unit)` — adds `"day"`/`"week"`/`"month"`/`"year"` (clamping month-end / leap-year dates)
  - `startOfWeek(date?)` / `endOfWeek(date?)` — ISO-8601 Monday..Sunday bounds (defaults to `today()`)
  - `startOfMonth(date?)` / `endOfMonth(date?)` / `startOfYear(date?)` / `endOfYear(date?)`
  - `year(date?)` / `month(date?)` / `day(date?)` / `weekday(date?)` (`1` = Monday .. `7` = Sunday)
  - `daysBetween(a, b)` — integer days from date `a` to date `b` (`null` if invalid)
  - `formatDate(d, fmt?)` — formats a date/timestamp using `YYYY`/`MM`/`DD`/`HH`/`mm` (defaults to `"YYYY-MM-DD"`)

### Column Default & Trigger Formulas

- **`default_formula`** (set via `create_table` / `add_column` / `update_column`, mutually exclusive with `default_value`): runs once on row creation with **no row context** (`row`, `children`, `parent`, `descendants`, `ref` are disallowed), e.g. `today()`, `addDays(today(), 7)`, `concat('Task-', formatDate(today(), 'YYYYMMDD'))`.
- **`trigger_formula`** (with `trigger_watch_columns` and `trigger_on_create`): runs on editable physical columns when watched columns change (or on create), receiving read-only `(row, old, value)` (`old` is `null` on create; `value` is the column's previous value), e.g. `row.status === 'Done' ? (value ?? today()) : value`.

## Workflow

1. **Inspect schema first**
   - Call `describe_table` to confirm exact physical column names, types, `reference` columns, and existing formula columns (so you don't introduce circular dependencies).

2. **Write defensive, null-safe expressions**
   - Always guard nullable cells (`row.qty ?? 0`, `ref("supplier_id")?.name ?? ""`, `children.length === 0`).
   - Prefer concise single expressions; use explicit `return` only when multi-step logic is clearer.
   - Avoid recursion or large loops that could exceed the 50 ms cell timeout.

3. **Apply and verify against live rows**
   - Call `upsert_formula_column` with `table`, `name`, `display_name`, `formula_expr`, and optional `unit` (e.g. `"%"`, `"¥"`).
   - Verify with `query_rows` or `get_tree` using `columns` limited to the inputs + new formula column (`include_formulas: true`, `omit_nulls: true`, small `limit` such as `20`).
   - Check every returned value for error objects (`#ERR`, `#CYCLE`, `#REF`, `#TIMEOUT`).

## Debugging Formula Errors

- **`#CYCLE`**: Two formula columns reference each other (or a parent/child formula cycle). Call `describe_table`, trace `row.<col>` / `children` / `parent` dependencies, and break the cycle.
- **`#REF`**: `ref("col")` points to a missing/non-reference column or broken target. Check `col_type == "reference"` and `ref_table` via `describe_table`.
- **`#TIMEOUT`**: Expression exceeded 50 ms or 256 KB stack. Remove nested O(n²) loops or unbounded recursion.
- **`#ERR`**: JS syntax or runtime TypeError (most commonly reading a property on `null`/`undefined`). Add optional chaining (`?.`) and `??` defaults.

## Examples

1. **True leaf-weighted Todo completion percentage (`progress`, `unit: "%"`, using `descendants`)**:
   ```js
   const leaves = descendants.filter(d => d._is_leaf);
   return leaves.length > 0
     ? round(leaves.filter(d => d.done).length / leaves.length * 100, 0)
     : (row.done ? 100 : 0);
   ```
2. **Bottom-up level-by-level Todo completion percentage (`children`)**:
   ```js
   children.length > 0
     ? round(avg(children.map(c => c.progress)), 0)
     : (row.status === "Done" ? 100 : 0)
   ```
3. **Inventory value with cross-table supplier lead alert**:
   ```js
   round((row.stock ?? 0) * (row.unit_cost ?? 0), 2)
   ```
   ```js
   const s = ref("supplier_id");
   return s ? `${s.name} (${s.lead_days ?? "?"}d)` : "Unassigned";
   ```
