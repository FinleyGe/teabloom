# MCP Server & 22 Tools

`teabloom-mcp` is an official Rust MCP SDK (`rmcp`) server that shares the exact same `teabloom-core` domain engine, PostgreSQL transactions, and QuickJS formula runtime as the desktop application. Any write performed by an AI agent broadcasts live to open Teabloom windows over `LISTEN/NOTIFY` and is tagged with `actor_source = "mcp"` in the row audit log.

## Transport Modes

### 1. Standard `stdio` (Local Agents)

Default mode for Claude Code, Cursor, Hermes Agent, and Claude Desktop. Logs go exclusively to `stderr` so `stdout` stays clean JSON-RPC.

```bash
DATABASE_URL="postgres://<user>:<password>@<host>:5432/teabloom" \
  /path/to/teabloom-mcp
```

### 2. Streamable HTTP (`--http`, Remote / Multi-Client)

Expose an HTTP MCP endpoint at `/mcp` protected by Bearer authentication:

```bash
DATABASE_URL="postgres://<user>:<password>@<host>:5432/teabloom" \
TEABLOOM_MCP_TOKEN="<your-secret-token>" \
  /path/to/teabloom-mcp --http 127.0.0.1:8787
```

Clients connect to `http://127.0.0.1:8787/mcp` with header `Authorization: Bearer <your-secret-token>`. `TEABLOOM_MCP_TOKEN` is mandatory whenever binding to a non-loopback address.

::: tip In-App MCP Helper (`Settings → MCP`)
Open **Settings → MCP** inside the Teabloom desktop app to auto-detect your local `teabloom-mcp` binary path, verify its version, and copy ready-to-use `stdio` or `--http` snippets with secret placeholders (Teabloom never writes plaintext database passwords or tokens into copied snippets).
:::

## Client Configuration Snippets

Replace placeholder paths, database URLs, and tokens with your own values.

### Claude Code

Add to `.mcp.json` (project) or `~/.claude.json` (user):

```json
{
  "mcpServers": {
    "teabloom": {
      "command": "/path/to/teabloom-mcp",
      "env": {
        "DATABASE_URL": "postgres://<user>:<password>@<host>:5432/teabloom"
      }
    }
  }
}
```

### Cursor

Add to `.cursor/mcp.json` (or Cursor Settings → MCP):

```json
{
  "mcpServers": {
    "teabloom": {
      "command": "/path/to/teabloom-mcp",
      "env": {
        "DATABASE_URL": "postgres://<user>:<password>@<host>:5432/teabloom"
      }
    }
  }
}
```

### Hermes Agent

Add under `mcp_servers` in `~/.hermes/config.yaml`:

```yaml
mcp_servers:
  teabloom:
    command: "/path/to/teabloom-mcp"
    env:
      DATABASE_URL: "postgres://<user>:<password>@<host>:5432/teabloom"
```

Or connect to a running Streamable HTTP server:

```yaml
mcp_servers:
  teabloom:
    url: "http://127.0.0.1:8787/mcp"
    headers:
      Authorization: "Bearer ${TEABLOOM_MCP_TOKEN}"
```

## All 22 MCP Tools

`teabloom-mcp` exposes 22 structured tools organized into four groups.

### Schema & Formula Management (9 Tools)

| Tool | Description |
| --- | --- |
| `list_tables` | List all registered Teabloom tables with display names, row counts, and tree view configuration. |
| `describe_table` | Inspect a table's full schema: physical columns, reference foreign keys, select choices, QuickJS formula expressions, and tree settings. |
| `create_table` | Create a new table atomically with typed physical columns and optional formula columns. |
| `update_table_meta` | Update a table's `display_name` and/or `tree_enabled` flag without altering columns or rows. |
| `add_column` | Add a new physical column (`text`, `number`, `integer`, `boolean`, `date`, `single_select`, `multi_select`, or `reference`). |
| `update_column` | Partially update a column's `display_name`, `col_type`, select choices, reference options, `unit`, `stepper`, or `width_px`. |
| `drop_column` | Drop a physical or formula column (refuses to drop the last remaining column). |
| `drop_table` | Permanently delete a table and its metadata (requires `confirm: true`). |
| `upsert_formula_column` | Create or update a QuickJS virtual formula column after verifying JS syntax, DAG acyclicity, and dry-run evaluation on sample rows. |

### Saved Views (4 Tools)

| Tool | Description |
| --- | --- |
| `list_views` | List all saved views for a table, including `filter_query`, structured filters, `group_by`, default sort, `hidden_columns`, and `column_order`. |
| `create_view` | Create a new saved view (`tree_grid`, `grid`, or `kanban`) with optional filters, `group_by`, sort, column visibility/order, and view-specific settings. |
| `update_view` | Partially update a saved view's name, `view_type` (`tree_grid`, `grid`, `kanban`, `gantt`), or configuration while preserving untouched namespaces. |
| `delete_view` | Delete a saved view by ID (refuses to delete the last remaining view on a table). |

### Row & Tree Read / Write (8 Tools)

| Tool | Description |
| --- | --- |
| `query_rows` | Query rows with structured filters (`eq`, `ne`, `contains`, `starts_with`, `gt`, `gte`, `lt`, `lte`, `in`, `not_in`, `is_null`), sibling sort, `columns` projection, `omit_nulls`, saved `view_id` reuse, pagination, and QuickJS formula evaluation. |
| `get_tree` | Fetch a nested JSON tree (or subtree from `root_id`) with optional `columns` projection, `omit_nulls`, `max_depth`, and bottom-up QuickJS tree rollup formulas. |
| `create_row` | Insert a new row with schema type validation and optional `parent_id` / `sort_order`. |
| `update_row` | Partially update a row by ID with strict optimistic locking via `expected_row_version` (returns latest row on conflict). |
| `delete_row` | Delete a row with an explicit `child_policy` (`reject`, `reparent`, or `cascade`) to prevent accidental subtree loss. |
| `move_node` | Reparent or reorder a tree node inside a transaction with recursive cycle protection. |
| `adjust_numeric` | Concurrency-safe atomic `col = col + delta` on `integer` or `number` columns with optional `min_value` / `max_value` bounds. |
| `batch_write_rows` | Atomically execute `1..=200` ordered operations (`create`, `update`, `delete`, `move_node`, `adjust_numeric`) in one transaction sharing one `batch_id`, with forward-only `client_ref` / `parent_ref` linking for single-call multi-level tree creation. |

### Audit & Observability (1 Tool)

| Tool | Description |
| --- | --- |
| `list_row_history` | Read-only audit log of row changes (`actor_source`: `desktop` / `mcp` / `rollback` / `external`, `op`, `changed_fields`, `before_data`, `after_data`, `batch_id`) for a single `row_id` or recent table-wide activity. |

## Token-Efficiency Best Practices

- Always pass `columns: [...]` and `omit_nulls: true` on `query_rows` and `get_tree`.
- Omit formula columns from `columns` when you only need raw fields — Teabloom automatically skips QuickJS evaluation for unrequested formulas.
- Push filtering into `query_rows` `filters` or reuse an existing `view_id` instead of pulling full tables into context.
- Use `batch_write_rows` with `client_ref` / `parent_ref` to create an entire task or inventory subtree in one round-trip.
