# MCP 服务端与 22 个工具

`teabloom-mcp` 基于官方 Rust MCP SDK（`rmcp`）构建，与桌面端共享同一套 `teabloom-core` 领域内核、PostgreSQL 事务与 QuickJS 公式引擎。AI Agent 的每一次写入都会通过 `LISTEN/NOTIFY` 实时广播到已打开的 Teabloom 窗口，并在审计日志中标记为 `actor_source = "mcp"`。

## 传输模式

### 1. 标准 `stdio` 模式（本地 Agent 默认）

适用于 Claude Code、Cursor、Hermes Agent 与 Claude Desktop。所有诊断日志均输出至 `stderr`，保证 `stdout` 保持纯净 JSON-RPC 通信。

```bash
DATABASE_URL="postgres://<user>:<password>@<host>:5432/teabloom" \
  /path/to/teabloom-mcp
```

### 2. Streamable HTTP 模式（`--http`，远程/多客户端）

在 `/mcp` 暴露支持 Bearer 鉴权的 Streamable HTTP 端点：

```bash
DATABASE_URL="postgres://<user>:<password>@<host>:5432/teabloom" \
TEABLOOM_MCP_TOKEN="<your-secret-token>" \
  /path/to/teabloom-mcp --http 127.0.0.1:8787
```

客户端请求 `http://127.0.0.1:8787/mcp` 并携带请求头 `Authorization: Bearer <your-secret-token>`。绑定非回环地址时必须设置 `TEABLOOM_MCP_TOKEN`。

::: tip 桌面端内置 MCP 配置助手（`Settings → MCP`）
在 Teabloom 桌面端打开 **设置 → MCP**，即可自动探测本地 `teabloom-mcp` 路径并验证版本，一键复制 Claude Code、Cursor 等客户端的 `stdio` 或 `--http` 配置片段（所有密码与 Token 均以占位符输出，绝不写入明文密钥）。
:::

## 客户端配置片段

请将示例中的可执行文件路径、数据库连接串与 Token 占位符替换为你的实际配置。

### Claude Code

添加到项目 `.mcp.json` 或用户级 `~/.claude.json`：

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

添加到 `.cursor/mcp.json`（或在 Cursor Settings → MCP 中配置）：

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

在 `~/.hermes/config.yaml` 的 `mcp_servers` 下添加 `stdio` 配置：

```yaml
mcp_servers:
  teabloom:
    command: "/path/to/teabloom-mcp"
    env:
      DATABASE_URL: "postgres://<user>:<password>@<host>:5432/teabloom"
```

或连接已启动的 Streamable HTTP 服务：

```yaml
mcp_servers:
  teabloom:
    url: "http://127.0.0.1:8787/mcp"
    headers:
      Authorization: "Bearer ${TEABLOOM_MCP_TOKEN}"
```

## 全部 22 个 MCP 工具总览

`teabloom-mcp` 提供 22 个强类型工具，按职责分为 4 组。

### 表结构与公式管理（9 个工具）

| 工具名 | 说明 |
| --- | --- |
| `list_tables` | 列出所有已注册的数据表及其显示名、行数与树形模式配置。 |
| `describe_table` | 查看指定表的完整 Schema，包括物理列、外键引用、选项列表、QuickJS 公式表达式与树形设置。 |
| `create_table` | 在单事务中原子创建新表，同时定义强类型物理列与可选公式列。 |
| `update_table_meta` | 更新表的 `display_name` 与/或 `tree_enabled` 开关，不影响现有列与数据行。 |
| `add_column` | 为现有表新增物理列（`text`、`number`、`integer`、`boolean`、`date`、`single_select`、`multi_select` 或 `reference`）。 |
| `update_column` | 局部更新列的 `display_name`、`col_type`、选项列表、外键配置、`unit`、`stepper` 或 `width_px`。 |
| `drop_column` | 删除物理列或公式列（拒绝删除表中仅剩的最后一列）。 |
| `drop_table` | 永久删除整张表及其元数据（必须显式传入 `confirm: true`）。 |
| `upsert_formula_column` | 创建或更新 QuickJS 虚拟公式列，保存前自动校验 JS 语法、DAG 无环与样本行 Dry-Run。 |

### 保存视图管理（4 个工具）

| 工具名 | 说明 |
| --- | --- |
| `list_views` | 列出指定表的全部已保存视图及其 `filter_query`、结构化筛选、`group_by`、默认排序、`hidden_columns` 与 `column_order`。 |
| `create_view` | 创建新的已保存视图（`tree_grid`、`grid` 或 `kanban`），支持配置筛选、分组、排序、列显隐与视图专属参数。 |
| `update_view` | 局部更新视图名称、`view_type`（`tree_grid` / `grid` / `kanban` / `gantt`）或配置项，同时保留未修改的命名空间。 |
| `delete_view` | 按 ID 删除指定视图（拒绝删除表上仅剩的最后一个视图）。 |

### 数据行与树形读写（8 个工具）

| 工具名 | 说明 |
| --- | --- |
| `query_rows` | 强大结构化查询：支持 `eq` / `ne` / `contains` / `starts_with` / `gt` / `gte` / `lt` / `lte` / `in` / `not_in` / `is_null`、同级排序、`columns` 列投影、`omit_nulls`、复用已保存 `view_id`、分页与 QuickJS 公式求值。 |
| `get_tree` | 通过递归查询拉取嵌套 JSON 树（或指定 `root_id` 的子树），支持 `columns` 投影、`omit_nulls`、`max_depth` 与自底向上公式汇总。 |
| `create_row` | 插入新行并进行 Schema 类型校验，支持指定 `parent_id` 与 `sort_order`。 |
| `update_row` | 按行 ID 局部更新字段，支持传入 `expected_row_version` 执行严格乐观锁（冲突时返回最新行以便协调）。 |
| `delete_row` | 删除指定行，必须显式指定 `child_policy`（`reject`、`reparent` 或 `cascade`）以防误删子树。 |
| `move_node` | 在事务中调整树节点的 `parent_id` 与/或同级 `sort_order`，内置递归防成环检查。 |
| `adjust_numeric` | 对 `integer` 或 `number` 列执行并发安全原子增减（`col = col + delta`），支持 `min_value` / `max_value` 边界约束。 |
| `batch_write_rows` | 在单事务中原子执行 `1..=200` 条有序操作（`create`、`update`、`delete`、`move_node`、`adjust_numeric`），共享同一审计 `batch_id`；支持前向 `client_ref` / `parent_ref` 一次调用建出多级树。 |

### 审计与可观测性（1 个工具）

| 工具名 | 说明 |
| --- | --- |
| `list_row_history` | 只读查询行级变更审计日志（包含 `actor_source`、`op`、`changed_fields`、`before_data`、`after_data`、`batch_id`），支持按单个 `row_id` 或整表近期活动查询。 |

## Token 高效使用建议

- 调用 `query_rows` 与 `get_tree` 时，始终传入仅需字段的 `columns: [...]` 并开启 `omit_nulls: true`。
- 不需要公式值时，从 `columns` 中省略公式列，Teabloom 会自动跳过无关 QuickJS 求值。
- 尽量将过滤条件卸载到 `query_rows` 的 `filters` 或直接复用 `view_id`，避免把整表拉入上下文。
- 需要写入多行或构建任务树/库存树时，优先使用 `batch_write_rows` 配合 `client_ref` / `parent_ref` 一次事务完成。
