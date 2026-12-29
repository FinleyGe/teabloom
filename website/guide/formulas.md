# QuickJS Formulas

Teabloom embeds a **sandboxed QuickJS (`rquickjs`)** JavaScript engine shared identically by both the desktop app (`teabloom`) and the MCP server (`teabloom-mcp`). Tables without formula columns short-circuit with zero runtime overhead.

## Execution Context

A formula can be a single JavaScript expression or a multi-statement block ending with `return`. Five bindings are injected into every evaluation:

| Binding | Description |
| --- | --- |
| `row` | Object containing the current row's physical columns and previously evaluated formula columns (e.g. `row.price`, `row.status`). |
| `children` | Array of direct child row objects, already evaluated **bottom-up** so parent formulas can safely aggregate child rollups. |
| `parent` | Direct parent row object, or `null` for top-level rows. Tree-aggregating columns that depend on `children` or `descendants` are excluded from `parent` to guarantee acyclicity. |
| `ref(colName)` | Resolves a `reference` column on the current row to the target row object, or `null` if unset or dangling (e.g. `ref("supplier_id")?.lead_days`). |
| `descendants` | Read-only preorder DFS array of **all** subtree descendants (never includes `row` itself; empty `[]` for leaves or flat tables), deterministically ordered by `(sort_order, id)`. |

Each object in `descendants` carries two read-only metadata properties:

- `d._depth`: Relative depth below `row` (`1` for direct children, `2` for grandchildren, etc.).
- `d._is_leaf`: `true` if the descendant has no children of its own.

## Built-In Helpers

The unified QuickJS formula runtime (shared by virtual formula columns, column `default_formula`, and column `trigger_formula`) preloads pure helper functions for common calculations:

- **Aggregation & Math**: `sum(arr)`, `avg(arr)`, `count(arr)`, `min(arr | ...nums)`, `max(arr | ...nums)`, `round(n, digits?)`, `floor(n)`, `ceil(n)`, `abs(n)`, `clamp(v, lo, hi)`.
- **Strings**: `concat(...vals)`, `upper(s)`, `lower(s)`, `trim(s)`.
- **Dates & Clock** (per-job injected `FormulaClock`): `today()`, `now()`, `addDays(date, days)`, `dateAdd(date, amount, unit)`, `startOfWeek(date?)`, `endOfWeek(date?)`, `startOfMonth(date?)`, `endOfMonth(date?)`, `startOfYear(date?)`, `endOfYear(date?)`, `year(date?)`, `month(date?)`, `day(date?)`, `weekday(date?)`, `daysBetween(a, b)`, `formatDate(d, fmt?)`.

## Default-Value & Trigger Formulas

Beyond read-only virtual `formula` columns, editable physical columns can also run QuickJS expressions on the same engine:

- **Default-Value Formula (`default_formula`)**: Evaluated once when creating a new row (no row context; e.g. `today()`, `addDays(today(), 7)`, `'Task-' + formatDate(today(), 'YYYYMMDD')`). Mutually exclusive with static `default_value`.
- **Column Trigger Formula (`trigger_formula`)**: Evaluated in topological order when watched physical columns (`trigger_watch_columns`) change (or on create when `trigger_on_create` is enabled). Receives read-only `(row, old, value)` — for example, automatically stamping a completion date while preserving manual edits: `row.status === "Done" ? (value ?? today()) : value`.

## Sandbox Limits & DAG Safety

Every formula runs in an isolated worker with no filesystem, network, or process globals:

| Guardrail | Limit |
| --- | --- |
| Per-cell execution timeout | **50 ms** |
| Per-batch evaluation timeout | **2,000 ms** |
| JS stack limit | **256 KB** |
| JS heap memory limit | **32 MB** |
| `descendants` max relative depth | **64 levels** |
| `descendants` max rows per node | **10,000 rows** |

- **DAG Cycle Detection**: Before saving a formula (via the Formula Studio panel or `upsert_formula_column`), Teabloom parses column dependencies and rejects circular references with `#CYCLE`.
- **Error Values**: Runtime exceptions surface cleanly as `#ERR`, timeouts as `#TIMEOUT`, and unresolved references as `#REF` without crashing the grid.
- **Large Subtrees**: If a row exceeds 10,000 descendants or 64 levels, `descendants` returns `#ERR` and recommends switching to bottom-up `children` rollups for `O(N)` incremental performance.

## Common Formula Examples

### Bottom-Up Task Progress Rollup

```js
if (children.length === 0) {
  return row.done ? 100 : 0;
}
return round(avg(children.map(c => c.progress_pct)), 0);
```

### Leaf-Only Subtree Inventory Value (`descendants`)

```js
const leaves = descendants.filter(d => d._is_leaf);
if (leaves.length === 0) {
  return round((row.qty ?? 0) * (row.unit_price ?? 0), 2);
}
return round(sum(leaves.map(d => (d.qty ?? 0) * (d.unit_price ?? 0))), 2);
```

### Cross-Table Lookup via `ref()`

```js
const supplier = ref("supplier_id");
return supplier ? `${supplier.name} (${supplier.lead_days}d)` : "—";
```

### Overdue Days Calculation

```js
if (!row.due_date || row.status === "Done") return null;
return daysBetween(today(), row.due_date);
```
