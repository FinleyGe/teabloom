# TreeGrid & Multi-View

Teabloom models every table with strongly typed PostgreSQL columns and optional parent-child hierarchy, then lets you project the same live data across **TreeGrid**, **Flat Grid**, **Kanban**, and **Gantt** views.

## TreeGrid Hierarchy Operations

When a table has tree mode enabled, rows form an ordered multi-level tree:

- **Inline Editing with CJK IME Safety**: Double-click any cell or press `Enter` / `F2` to edit inline. Input fields protect CJK composition so pressing `Enter` to confirm an IME candidate never prematurely commits the cell.
- **Drag-and-Drop Reordering**: Grab the row number handle (`#`) on hover to drag a row (along with its subtree) to a new position:
  - Drop on the **top 25%** of a row to place **Before** it.
  - Drop on the **middle 50%** to nest **Into** it (automatically expands the target parent).
  - Drop on the **bottom 25%** to place **After** it (or as its first child if the target is expanded with children).
  - Built-in cycle protection prevents dropping an ancestor into its own descendant.
- **Hover `+` Quick Sub-Item**: Hover any row in TreeGrid and click the `+` button on the primary column to instantly create a child row, auto-expand the parent, and enter inline editing.
- **Parent Block Highlighting**: Selecting a child row or an expanded parent softly highlights the entire top-level subtree block (accent left bar, subtle top/bottom borders, and vertical guide lines) so nested context stays clear at a glance.
- **Keyboard Tree Navigation**: Use `Alt + ↑ / ↓` to reorder siblings, `Cmd/Ctrl + ]` to indent under the previous sibling, `Cmd/Ctrl + [` to outdent, and `Space` to fold/unfold.

## Column Types & Ergonomics

Teabloom supports 8 physical column types plus virtual QuickJS formula columns:

| Column Type | Highlights |
| --- | --- |
| `text` | Inline editing, optional **WYSIWYG Markdown** (`Enable Markdown` toggle — clean single-line cell previews, live Obsidian-style editing in Detail Card, and centered Focus Modal with WYSIWYG / Raw Source toggle), and optional default values. |
| `url` | Dedicated safe link column (`http` / `https` / `mailto`) with automatic `https://` completion and one-click external open. |
| `integer` / `number` | Optional display units (e.g. `%`, `$`, `h`) and inline `−/+` atomic numeric steppers for concurrency-safe increments. |
| `boolean` | One-click checkbox toggle (`Space`). |
| `date` | Unified calendar **Date Picker** (ISO Monday-first 6×7 grid, quick month/year jump, keyboard navigation, Today/Clear) used consistently across grid cells, Detail Card, batch edits, and date filters. |
| `single_select` / `multi_select` | Searchable dropdowns, instant on-the-fly option creation, custom per-option colors, and custom option order sorting (with inline option reordering). |
| `reference` | Cross-table foreign key displaying referenced labels (`↗ Acme Tea Co.`) with inline picker pills. |
| `attachment` | Multi-file image/attachment uploads with optional S3-compatible object storage, grid thumbnails, in-app lightbox preview, and SHA-256 verified downloads. |
| `created_at` / `updated_at` | Read-only virtual system timestamp columns projected directly from row audit timestamps. |
| `formula` | Read-only virtual column evaluated in the sandboxed QuickJS engine. |

Additional grid ergonomics:

- **Frozen Primary Column & Persisted Widths**: The primary column can stay frozen while horizontally scrolling wide tables; dragged column widths persist automatically per table.
- **System Timestamps**: Toggle built-in `created_at` and `updated_at` metadata columns in any view.
- **Double-Click Column Header**: Rename columns inline or open the header popover to adjust type, choices, unit, stepper, or default value.

## Command Palette (`Cmd/Ctrl + K`)

Press `Cmd/Ctrl + K` anywhere in the workspace to open the Zed-style global Command Palette with Unicode/CJK fuzzy matching and bilingual aliases. Quickly jump to tables, switch views, run actions (create row, import/export, toggle panels, reset dock layout), or locate rows in the current table.

## Conditional Formatting, Structured Filters & Group By

- **Multi-Column Sort & Custom Option Order**: Chain up to 8 sort rules via the unified toolbar Sort panel or column header context menus, including custom option-order sorting for `single_select` columns.
- **Conditional Formatting**: Define column-level or whole-row highlight rules (`=`, `≠`, contains, numeric/date comparisons, is true/false, is empty) with custom background color, text color, bold, and strikethrough.
- **Structured Filters**: Combine field-level predicates across all column types with top-level `AND` / `OR` logic, closed date/number ranges (`Between`), and full-text search. In ungrouped TreeGrid mode, matching rows keep their ancestor chain visible as dimmed context rows.
- **Group By & Subtotals**: Group rows by any `single_select` column into collapsible sections ordered by option definition (with an Uncategorized group at the bottom) and column-aligned `Count` / `Sum` / `Avg` group header subtotals. Disabling Group By immediately restores your TreeGrid hierarchy and expanded state.

## Multi-View Projections

Every table can save multiple named views with independent filters, sorting, hidden columns, and view types — plus one-click **Duplicate View** and **Lock View** (desktop + MCP) to prevent accidental configuration changes:

- **TreeGrid & Flat Grid**: Switch between hierarchical tree mode and flat tabular mode while keeping all row relationships intact.
- **Kanban Board**: Projects rows into lanes driven by a `single_select` column (plus an Unassigned lane). Drag cards across lanes to update status atomically with one-step Undo/Redo, collapse lanes into vertical strips, create cards inline with `+ New`, and use right-click context menus on cards, lanes, and canvas.
- **Gantt Chart**: Split-pane timeline with synchronized vertical scrolling (tree structure on the left, Day/Week/Month timeline on the right). Features a red "Today" line with a Jump-to-Today button, milestone markers for single-date rows, automatic read-only summary bars for undated parent rows spanning their descendants, and direct drag-to-shift or edge-drag-to-resize with optimistic locking and Undo/Redo.
