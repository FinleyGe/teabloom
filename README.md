# Teabloom

Native high-performance TreeGrid & structured data workspace built with **Rust + GPUI (`gpui-kit`) + QuickJS + PostgreSQL + MCP**.

![Teabloom Workspace — Hierarchical Todo Tasks & QuickJS Formulas](assets/screenshot-main.png)

See [docs/design.md](docs/design.md) for the full architecture and roadmap.

## Screenshots

### Multi-Level Warehouse Inventory & Atomic Steppers
4-level `Warehouse → Zone → Shelf → SKU` hierarchy with inline `−/+` atomic quantity steppers, `single_select` pills, linked Detail Card, and QuickJS tree-rollup formulas (`total_qty`, `stock_value`).

![Warehouse Inventory TreeGrid](assets/screenshot-inventory.png)

### 10,000-Row Virtual-Scrolled TreeGrid
Native GPUI virtual scrolling over a 10,000-row, 4-level tree table with instant folding, filtering, and live rollups.

![10,000-Row Stress Bench](assets/screenshot-stress.png)

## What's in v0.1.0

- **Full Schema & Table Management (UI + MCP)**: Create tables (`+ New`), add/drop physical & formula columns (`Schema`), drop tables with confirmation, and configure inline `−/+` atomic numeric steppers per column.
- **Native Virtual-Scrolled TreeGrid**: Multi-level `parent_id` hierarchy with inline editing, CJK IME guard, sibling sorting, ancestor-preserving search filter, and interactive node reordering (`Alt+↑/↓`), indent/outdent (`Cmd/Ctrl + ] / [`), and parent picker in the Detail Card.
- **Sandboxed QuickJS Formula Engine (`rquickjs`)**: Shared across both the desktop app (`teabloom`) and MCP server (`teabloom-mcp`), with 256 KB stack / 32 MB memory / 50 ms timeout limits, DAG dependency sorting & cycle detection, incremental tree-rollup recomputation (`children`, `parent`, `ref()`), and zero-cost short-circuiting on formula-free tables.
- **Cross-Table `reference` Columns**: Display referenced labels (`↗ Acme Tea Co.`) and pick values inline via pills or in the Detail Card.
- **Multi-Widget Linked Dock Workspace (`DockArea`)**:
  - **TreeGrid Panel**: Virtual-scrolled hierarchical grid with inline editing & keyboard navigation.
  - **Detail Card Panel**: Reactive inspector, inline editor, and tree parent mover linked via `SelectionChannel`.
  - **Summary & QuickJS Formula Studio Panel**: Live table rollups plus interactive formula dry-run, save, and delete.
  - Drag/split/rearrange tabs freely; layout changes are debounced and persisted to `teabloom_meta.pages`.
- **PostgreSQL `LISTEN/NOTIFY` Live Sync + Local SWR Disk Cache**: 16 ms coalesced incremental row patching across multiple desktop windows and MCP writes, instant cold-start hydration from credential-safe SHA-256 disk cache (`~/.cache/teabloom` / `~/Library/Caches/teabloom`), blocking Skeleton / non-blocking Spinner loading states, and read-only offline cache fallback.
- **In-App PostgreSQL Connection Settings**: Test and save `postgres://...` URLs directly from the sidebar (`Database Connection`) to `~/.config/teabloom/config.toml` (`0600` permissions).
- **First-Class MCP Server (`teabloom-mcp`)**: Official Rust SDK (`rmcp`) exposing 14 tools (schema DDL + row/tree CRUD + QuickJS formulas) over `stdio` (default) and Streamable HTTP (`--http`) with Bearer auth.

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

#### Exposed MCP Tools (14)

| Tool | Description |
|---|---|
| `list_tables` | List all Teabloom tables and row counts |
| `describe_table` | Inspect columns, types, reference targets, and formula expressions |
| `create_table` | Create a new table atomically with typed physical and optional formula columns |
| `add_column` | Add a new physical column (`text`, `integer`, `number`, `boolean`, `date`, `single_select`, `multi_select`, `reference`) |
| `drop_column` | Drop a physical or formula column (refuses to drop the last remaining column) |
| `drop_table` | Permanently delete a table and its metadata (requires `confirm: true`) |
| `query_rows` | Filter, sort, and paginate rows with evaluated QuickJS formulas |
| `get_tree` | Fetch a nested JSON tree (or subtree from `root_id`) with evaluated formulas |
| `create_row` | Insert a row (root or child via `parent_id`) |
| `update_row` | Patch fields with optimistic locking (`expected_version`) |
| `delete_row` | Delete a row with `reject`, `reparent`, or `cascade` child policy |
| `move_node` | Reparent or reorder a tree node with cycle protection |
| `adjust_numeric` | Concurrency-safe atomic `col = col + delta` with optional `min`/`max` bounds |
| `upsert_formula_column` | Validate, DAG-check, dry-run, and persist a QuickJS formula column |

## Controls

- **Double-click cell / `Enter`** (in TreeGrid): Start inline edit (typed text/number/date input with CJK IME guard, or inline choice pills for `single_select` / compact `reference` columns)
- **`Esc`**: Cancel inline edit
- **`Space`**: Toggle checkbox on boolean cells, or fold/unfold tree nodes on parent rows
- **`Cmd/Ctrl + N` / `Cmd/Ctrl + Shift + N`**: Add sibling row / add child row
- **`Cmd/Ctrl + Backspace`**: Delete selected row
- **`Alt + ↑ / ↓`**: Move selected row up / down among siblings
- **`Cmd/Ctrl + ]` / `Cmd/Ctrl + [`**: Indent (make child of previous sibling) / outdent selected row
- **`Cmd/Ctrl + Q`**: Quit Teabloom
- **Click chevron**: Expand / collapse tree subtree
- **Column header click**: Sibling-level sort preserving tree hierarchy
- **Filter box**: Real-time full-row search preserving ancestor hierarchy as dimmed context rows
- **Drag Dock tabs / Reset Dock Layout**: Rearrange panels freely; layout persists automatically to PostgreSQL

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
