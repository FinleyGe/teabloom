# Teabloom

Native high-performance TreeGrid & structured data workspace built with **Rust + GPUI (`gpui-kit`) + QuickJS + SQLite / PostgreSQL + MCP**.

![Teabloom Workspace — Hierarchical Todo Tasks & QuickJS Formulas](assets/screenshot-main.png)

See [docs/design.md](docs/design.md) for the full architecture and roadmap.

## Screenshots

### Multi-Level Warehouse Inventory & Atomic Steppers
4-level `Warehouse → Zone → Shelf → SKU` hierarchy with inline `−/+` atomic quantity steppers, `single_select` pills, linked Detail Card, and QuickJS tree-rollup formulas (`total_qty`, `stock_value`).

![Warehouse Inventory TreeGrid](assets/screenshot-inventory.png)

### 10,000-Row Virtual-Scrolled TreeGrid
Native GPUI virtual scrolling over a 10,000-row, 4-level tree table with instant folding, filtering, and live rollups.

![10,000-Row Stress Bench](assets/screenshot-stress.png)

## What's in v0.2.0

- **Local SQLite & PostgreSQL Backends + Multi-Workspace Profiles**: Start immediately with a zero-setup local single-file **SQLite** database (`sqlite://...`) or connect to **PostgreSQL 15+** with `LISTEN/NOTIFY` 16 ms live sync, credential-safe SHA-256 local SWR disk cache, and offline read-only fallback. Switch across multiple Workspace profiles with operator audit attribution, bilingual starter templates, and 4-step interactive onboarding.
- **Native Virtual-Scrolled TreeGrid & Multi-View Projections**:
  - **TreeGrid & Flat Grid**: Multi-level `parent_id` hierarchy with inline editing, CJK IME guard, active parent subtree highlighting, drag-and-drop row reordering with hover `+` quick-add child button, frozen primary column, persisted column widths, Excel-style fill handle, multi-row selection & batch operations, and direct TSV/Excel paste.
  - **Kanban & Gantt Views**: Drag-and-drop Kanban lanes (with lane collapse and context menus) and interactive Gantt timeline scheduling (Day/Week/Month zoom, milestones, and descendant summary bars).
  - **View Ergonomics**: Multi-column sort (up to 8 chained rules) with custom `single_select` option order, structured `AND`/`OR` filters, `single_select` Group By with column-aligned `Count`/`Sum`/`Avg` subtotals, **Duplicate View**, and **Lock View** (desktop + MCP).
- **Rich Column Types & WYSIWYG Markdown**:
  - **WYSIWYG Markdown `Text` Columns**: Per-column `Enable Markdown` toggle (metadata-only, no `ALTER TABLE`), clean single-line cell previews, live Obsidian-style WYSIWYG editing inside `DetailCardPanel`, and a centered Markdown Focus Modal with WYSIWYG / Raw Source toggle.
  - **Practical Column Types**: Unified calendar **Date Picker**, safe `URL` columns, read-only system timestamps (`created_at` / `updated_at`), cross-table `reference` columns, inline `−/+` atomic numeric steppers, searchable select dropdowns with custom colors & conditional styling, and `Attachment` columns with optional S3-compatible object storage.
- **Sandboxed QuickJS Formula Engine (`rquickjs`)**: Shared across desktop (`teabloom`) and MCP (`teabloom-mcp`) with 256 KB stack / 32 MB memory / 50 ms timeout limits, DAG cycle detection, recursive `descendants` rollups (`row`, `children`, `parent`, `descendants`, `ref()`), and zero-cost short-circuiting on formula-free tables.
- **Linked Dock Workspace, Chart Widget & Plugin Host (`gpui-shell`)**:
  - Draggable/splittable `DockArea` with **TreeGrid**, **Detail Card** (with row-level **Audit History & One-Click Rollback**), **Summary & Formula Studio**, and the built-in general-purpose **Chart Widget** (`ChartWidgetPanel`).
  - Read-only **`gpui-shell` QuickJS Plugin Host** (`Settings → Plugins`) for custom Dock panels with minimal-privilege sandboxing.
- **Command Palette, In-App Changelog & CSV/JSON Import–Export**: Global `Cmd/Ctrl+K` fuzzy search across actions/workspaces/tables/views/rows, embedded offline **In-App Changelog** viewer, RFC 4180 CSV (UTF-8 BOM) & JSON import/export with single-transaction Undo/Redo, Light/Dark/System themes, EN/`zh-CN` localization, and dual-platform releases (`macOS arm64` + `Linux x86_64`) with in-app update checks.
- **First-Class MCP Server (`teabloom-mcp`) & Official Skills**: Official Rust SDK (`rmcp`) exposing **22 tools** (schema DDL, views, row/tree CRUD, atomic `batch_write_rows`, QuickJS formulas, and read-only `list_row_history`) over `stdio` and Streamable HTTP (`--http`) with Bearer auth, plus 5 portable Agent Skills in `skills/`.

## Quickstart

### 1. Run Desktop App (`teabloom`)

Launch directly — you can either configure PostgreSQL in-app via **Database Connection** in the sidebar, or set `DATABASE_URL` / `~/.config/teabloom/config.toml`:

```toml
database_url = "postgres://postgres:postgres@localhost:5432/teabloom"
```

```bash
cargo run -p teabloom-app
# or build release binaries (`target/release/teabloom` and `target/release/teabloom-mcp`):
cargo build --release --workspace
```

On first connection, Teabloom automatically runs embedded migrations (`teabloom_meta` + `teabloom_data` + `LISTEN/NOTIFY` triggers) and seeds sample `suppliers`, `todos`, and `inventory` tables if the database is empty. Open **Dev Tools** in the sidebar to seed sample data or benchmark a 10,000-row, 4-level tree table in PostgreSQL.

### 2. Run without PostgreSQL (Demo Mode)

If PostgreSQL is not configured yet, Teabloom launches immediately in local in-memory Demo Mode with QuickJS formulas active and preloaded with:
- **Suppliers** (referenced by Inventory)
- **Todo Tasks** (3-level task hierarchy with `progress_pct` tree-rollup formula)
- **Warehouse Inventory** (4-level Warehouse → Zone → Shelf → SKU hierarchy with atomic `−/+` stock controls, `supplier_id` reference column, and `total_value` / `stock_alert` formulas)
- **Stress Bench (10,000 rows)** (formula-free 4-level tree for virtual scrolling & filter-with-ancestors benchmarking)

### 3. Run the MCP Server (`teabloom-mcp`)

#### Standard `stdio` mode (Claude Desktop / Claude Code / Cursor / Delta)

```bash
DATABASE_URL="postgres://postgres:postgres@localhost:5432/teabloom" \
  cargo run -p teabloom-mcp
```

Example MCP client config:

```json
{
  "mcpServers": {
    "teabloom": {
      "command": "/path/to/target/release/teabloom-mcp",
      "env": {
        "DATABASE_URL": "postgres://postgres:postgres@localhost:5432/teabloom"
      }
    }
  }
}
```

#### Streamable HTTP mode (remote / multi-client)

```bash
DATABASE_URL="postgres://postgres:postgres@localhost:5432/teabloom" \
TEABLOOM_MCP_TOKEN="your-secret-token" \
  cargo run -p teabloom-mcp -- --http 127.0.0.1:8787
```

Clients send `Authorization: Bearer your-secret-token` to `http://127.0.0.1:8787/mcp`. (`TEABLOOM_MCP_TOKEN` is mandatory when binding a non-loopback address; on loopback `127.0.0.1`, omitting it logs a warning and accepts loopback-only requests.)

### 4. Self-Host Web Workspace (`teabloom-server` + GPUI WASM)

Build the optimized, pre-compressed GPUI WebAssembly bundle into `dist/web/` and serve the Web UI, REST API (`/api/v1/*`), SSE live sync (`/api/v1/events`), and MCP (`/mcp`) from a single `teabloom-server` process:

```bash
# 1. Build Web bundle (requires wasm32-unknown-unknown target, wasm-bindgen, wasm-opt, brotli, gzip)
bash scripts/build-web.sh

# 2. Generate an Argon2id admin password hash (required when binding non-loopback addresses)
printf 'your-strong-password\n' | cargo run --release -p teabloom-server -- --hash-password

# 3. Start teabloom-server (SQLite or PostgreSQL)
TEABLOOM_ADMIN_PASSWORD_HASH='$argon2id$...' \
  cargo run --release -p teabloom-server -- \
    --bind 127.0.0.1:8788 \
    --database-url "sqlite://$HOME/.local/share/teabloom/web.db" \
    --static-dir dist/web
```

- **HTTPS Reverse Proxy (Recommended for Remote Access)**: Terminate TLS in front of `127.0.0.1:8788` (e.g. Caddy or Nginx) and disable proxy response buffering for `/api/v1/events` so SSE live sync streams immediately.
- **Browser Clipboard Requirement**: Browsers only expose `navigator.clipboard` in a **Secure Context** (`https://` or `http://localhost` / `http://127.0.0.1`). Over plain LAN `http://<ip>`, Teabloom Web stays functional and safely guards clipboard writes without crashing, while HTTPS enables full copy/paste ergonomics.
- **Browser Graphics Requirement**: Requires a modern browser with **WebGPU** or **WebGL2** and **WebAssembly** enabled (automatic fallback page is displayed if unsupported).

#### Exposed MCP Tools (22)

| Tool | Description |
|---|---|
| `list_tables` | List all Teabloom tables and row counts |
| `describe_table` | Inspect columns, types, options (including `markdown`), reference targets, and formula expressions |
| `create_table` | Create a new table atomically with typed physical and optional formula columns |
| `update_table_meta` | Update table display metadata |
| `add_column` | Add a new physical column (`text`, `integer`, `number`, `boolean`, `date`, `url`, `single_select`, `multi_select`, `reference`, `attachment`, `created_at`, `updated_at`) |
| `update_column` | Update column metadata, display options, choices order, or `markdown` flag |
| `drop_column` | Drop a physical or formula column (refuses to drop the last remaining column) |
| `drop_table` | Permanently delete a table and its metadata (requires `confirm: true`) |
| `list_views` | List saved views and their configuration (filters, multi-column `sorts`, `group_by`, `locked`, Kanban/Gantt config) |
| `create_view` | Create a named view (`tree_grid`, `grid`, `kanban`, `gantt`) |
| `update_view` | Update or lock/unlock a view configuration |
| `delete_view` | Delete a view (rejects locked views) |
| `query_rows` | Filter, multi-column sort, project columns, and paginate rows with evaluated QuickJS formulas |
| `get_tree` | Fetch a nested JSON tree (or subtree from `root_id`) with evaluated formulas |
| `create_row` | Insert a row (root or child via `parent_id`) |
| `update_row` | Patch fields with optimistic locking (`expected_version`) |
| `delete_row` | Delete a row with `reject`, `reparent`, or `cascade` child policy |
| `move_node` | Reparent or reorder a tree node with cycle protection |
| `adjust_numeric` | Concurrency-safe atomic `col = col + delta` with optional `min`/`max` bounds |
| `batch_write_rows` | Execute 1–200 mixed row/tree mutations in one atomic transaction (with `client_ref`/`parent_ref`) |
| `upsert_formula_column` | Validate, DAG-check, dry-run, and persist a QuickJS formula column |
| `list_row_history` | Read-only row-level audit history with actor attribution and field diffs |

## Controls

- **`Cmd/Ctrl + K`**: Open Global Command Palette (fuzzy search actions, workspaces, tables, views, rows, and Changelog)
- **Double-click cell / `Enter` / `F2`** (in TreeGrid): Start inline edit (typed input with CJK IME guard, Date Picker, select pills, or Markdown Focus Modal on Markdown-enabled `Text` columns)
- **`Esc`**: Cancel inline edit or close active modal/panel
- **`Space`**: Toggle checkbox on boolean cells, or fold/unfold tree nodes on parent rows
- **`Cmd/Ctrl + N` / `Cmd/Ctrl + Shift + N`**: Add sibling row / add child row
- **`Cmd/Ctrl + Backspace`**: Delete selected row(s)
- **`Alt + ↑ / ↓`**: Move selected row(s) up / down among siblings
- **`Cmd/Ctrl + ]` / `Cmd/Ctrl + [`**: Indent (make child of previous sibling) / outdent selected row(s)
- **`Cmd/Ctrl + Q`**: Quit Teabloom
- **Click chevron**: Expand / collapse tree subtree
- **Sort panel / column header right-click**: Configure multi-column sorting (up to 8 rules) and custom `single_select` option order
- **Filter box & Structured Filters**: Real-time full-row search and `AND`/`OR` field filters preserving ancestor hierarchy as dimmed context rows
- **Drag Dock tabs / Reset Dock Layout**: Rearrange panels freely; layout persists automatically

## Tests

```bash
# Offline unit tests (default)
cargo test --workspace

# Zero-warning lint check
cargo clippy --workspace --all-targets -- -D warnings

# Live PostgreSQL integration suite (creates & drops isolated temporary databases; also bootstraps `teabloom_test`)
TEABLOOM_TEST_ADMIN_URL="postgres://<user>:<pass>@<host>:5432/postgres" \
  cargo test -p teabloom-core --test pg_integration -- --ignored --test-threads=1
```

## License

Apache-2.0 — see [LICENSE](LICENSE).
