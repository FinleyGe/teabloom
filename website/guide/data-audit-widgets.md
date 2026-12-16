# Data Operations, Audit & Dock Widgets

Beyond interactive cell editing, Teabloom provides transactional bulk operations, clipboard and file workflows, row-level audit rollback, and linked Dock widgets.

## Multi-Select & Batch Operations

Select multiple rows using the checkbox column, `Cmd/Ctrl + Click`, `Shift + Click`, `Shift + ↑ / ↓`, `Shift + Space`, or `Cmd/Ctrl + A`:

- **Batch Edit**: Update one or more columns across all selected rows in a single atomic transaction (including the calendar Date Picker for `date` columns).
- **Batch Duplicate (`Cmd/Ctrl + D`)**: Clone selected rows in place.
- **Batch Tree Actions**: Indent, outdent, or reorder selected rows together.
- **Batch Delete**: Delete selected rows with explicit subtree protection.
- **One-Step Undo / Redo**: Every batch operation records a single atomic Undo entry (`Cmd/Ctrl + Z` / `Cmd/Ctrl + Shift + Z`).

## TSV / Excel Paste & CSV / JSON Import–Export

### Direct TSV / Excel Paste

Copy cells from Excel, Google Sheets, Numbers, or another Teabloom view (`Cmd/Ctrl + C`) and paste directly into the grid (`Cmd/Ctrl + V` or via right-click **Paste / Paste as New Rows**):

- Handles Excel quote escaping, UTF-8 BOM, and trailing newlines.
- Automatically detects self-copied headers when pasting within Teabloom.
- Silently skips read-only formula columns.
- Appends overflow rows at the bottom of the table and warns if pasted columns exceed the right edge.
- Guardrails: up to **10 MiB**, **5,000 rows**, and **50,000 cells** per atomic paste transaction, with one-step Undo/Redo.

### CSV & JSON Import / Export

- **Export**: Export either the current filtered/sorted view or the full table to RFC 4180 CSV (with UTF-8 BOM for Excel compatibility) or structured JSON, including evaluated formula values and tree hierarchy columns.
- **Import**: Preview incoming rows, map columns interactively, validate all 8 physical column types, and reconstruct up to 3-level out-of-order trees with cycle detection inside a single PostgreSQL transaction (up to **10 MiB** / **5,000 rows**).

## Row-Level Audit History & One-Click Rollback

Every row insert, update, delete, batch import, TSV paste, or MCP mutation is automatically recorded with:

- **Actor Attribution**: Distinguishes `desktop`, `mcp`, `rollback`, and `external` database writes.
- **Field Diffs & Batch IDs**: Captures `changed_fields`, `before_data`, `after_data`, and shared `batch_id` for bulk operations.
- **One-Click Rollback (Desktop Only)**: Open any row in the **Detail Card** and switch to the **History** tab to inspect changes and roll back to a prior state. Rollback is schema-drift safe (ignores dropped columns and validates current types). MCP agents have read-only access via `list_row_history` and cannot trigger rollbacks.

## Built-In Dock Widgets

Teabloom's `DockArea` lets you drag, split, and persist workspace panels. In addition to the **TreeGrid**, **Detail Card**, and **Summary & Formula Studio** panels, three built-in Dock widgets are available:

1. **Chart Card**: Live aggregation (`Count`, `Sum`, `Avg`) over the current view's visible rows (skips group headers and ignores `null` / `#ERR`). Switch between horizontal bar and vertical column charts, reuse `single_select` option colors, and automatically bucket long tails into **Top 10 + Other**.
2. **Markdown Notes Card**: Lightweight Markdown notes (`#`–`###`, lists, task checkboxes, blockquotes, inline code, fenced code blocks) with **32 KiB** limit, CJK IME safety, and toggleable **Table-scoped** or **Workspace-scoped** storage.
3. **Low-Stock Alert Card**: Automatically detects quantity/threshold columns (e.g. `qty` / `min_qty`) or compares against a fixed threshold (`≤` / `<`), scans all leaf rows (even those hidden by active filters), ranks shortages by severity (red / amber), and jumps straight to the affected row in TreeGrid + Detail Card on click.

## Keyboard Shortcuts

| Shortcut | Action |
| --- | --- |
| `Cmd/Ctrl + K` | Open Global Command Palette |
| `Enter` / `F2` / Double-click | Start inline cell edit |
| `Esc` | Cancel edit or clear selection |
| `Space` | Toggle boolean checkbox or fold/unfold tree node |
| `Cmd/Ctrl + N` / `Cmd/Ctrl + Shift + N` | Add sibling row / add child row |
| `Cmd/Ctrl + D` | Duplicate selected row(s) |
| `Cmd/Ctrl + Backspace` | Delete selected row(s) |
| `Alt + ↑ / ↓` | Move selected row(s) up / down among siblings |
| `Cmd/Ctrl + ]` / `Cmd/Ctrl + [` | Indent / outdent selected row(s) |
| `Cmd/Ctrl + Z` / `Cmd/Ctrl + Shift + Z` | Undo / Redo |
| `Cmd/Ctrl + C` / `Cmd/Ctrl + V` | Copy TSV / Paste TSV |
| `Cmd/Ctrl + F` | Focus table search filter |
| `Cmd/Ctrl + R` | Refresh table from PostgreSQL |
| `Cmd/Ctrl + B` / `Cmd/Ctrl + Opt + B` | Toggle left sidebar / right dock panels |
| `Cmd/Ctrl + Q` | Quit Teabloom |
