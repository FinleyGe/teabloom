---
name: teabloom-formula-authoring
description: Author, verify, and debug sandboxed QuickJS formula columns in Teabloom, including bottom-up tree rollups (children), parent inheritance, and cross-table ref() lookups.
---

# Teabloom Formula Authoring

Use this skill when creating or updating calculated columns (`upsert_formula_column`) or diagnosing formula errors (`#ERR`, `#CYCLE`, `#REF`, `#TIMEOUT`) in Teabloom.

## Runtime Contract (QuickJS Sandbox)

Every formula runs inside a sandboxed QuickJS worker with strict limits (**50 ms** per cell, **2 s** per batch, **256 KB** stack, **32 MB** heap) and no I/O or network globals.

### Available Parameters

Formulas receive four arguments and can be either a single JS expression or a statement block with `return`:
- `row`: object of current row's physical and earlier formula column values (e.g. `row.price`, `row.status`).
- `children`: array of direct child row objects (already evaluated bottom-up, so a parent formula can safely read `children.map(c => c.my_rollup_col)`).
- `parent`: direct parent row object or `null` for top-level rows.
- `ref(colName)`: resolves a `reference` column on the current row to the referenced target row object, or `null` if unset/dangling (e.g. `ref("supplier_id")?.lead_days`).

### Built-in Helper Functions

- `sum(arr)` — sums finite numbers in an array (`0` if empty/non-array)
- `count(arr)` — counts non-null/non-undefined items
- `avg(arr)` — arithmetic mean of finite numbers (`0` if none)
- `min(arr)` / `max(arr)` — minimum/maximum finite number (`null` if none)
- `round(n, digits)` — rounds `n` to `0..=10` decimal places (`null` if non-number)
- `clamp(v, lo, hi)` — clamps `v` to `[lo, hi]`
- `daysBetween(a, b)` — integer days from date `a` to date `b` (`null` if invalid)
- `formatDate(d)` — formats a date value as `YYYY-MM-DD`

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

1. **Bottom-up Todo completion percentage (`progress`, `unit: "%"`)**:
   ```js
   children.length > 0
     ? round(avg(children.map(c => c.progress)), 0)
     : (row.status === "Done" ? 100 : 0)
   ```
2. **Inventory value with cross-table supplier lead alert**:
   ```js
   round((row.stock ?? 0) * (row.unit_cost ?? 0), 2)
   ```
   ```js
   const s = ref("supplier_id");
   return s ? `${s.name} (${s.lead_days ?? "?"}d)` : "Unassigned";
   ```
