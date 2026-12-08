# P0 实施计划：MCP 完备化、配置助手、官方 Skills 与行级审计回滚

> 关联总表：[docs/roadmap.md](../roadmap.md)（`Now / P0 — MCP & Skills`）  
> 长期架构：[docs/design.md](../design.md)（本计划交付后，将持久架构决策回写至 `docs/design.md`）

---

## 1. 目标与非目标

### 核心目标
让 Teabloom 成为 **AI-Agent 优先（Agent-First）** 的本地桌面 + PostgreSQL 结构化数据工作台，围绕高频自用场景（个人 Todo 树、家庭/个人仓储、日常项目跟踪）打通四条闭环：

1. **可回溯的信任底座**：所有桌面端人工修改与 MCP Agent 写入均在 PostgreSQL 事务内自动记录行级前后快照与来源（`desktop` / `mcp` / `rollback`），支持在桌面右侧详情面板查看历史并一键回滚。
2. **高吞吐、低 Token 消耗的 MCP 工具集**：补齐多视图 CRUD、列/表元数据编辑、单事务多行批量写入（支持临时 `client_ref` 一次建整棵父子树）、`query_rows` / `get_tree` 列投影与严谨条件筛选。
3. **零摩擦客户端接入**：桌面设置页新增 MCP 分栏，自动探测 `teabloom-mcp` 路径，一键复制 Delta / Claude Code / Cursor 的 `stdio` 与 `--http` 配置片段（绝不泄露数据库密码与真实 Token）。
4. **开箱即用的官方 Skills 套件**：在仓库顶层 `skills/` 沉淀 5 个标准 `SKILL.md` 技能，覆盖建表建模、QuickJS 公式编写排错、CSV/Markdown/Grist 导入、杂乱文本拆解 Todo 树、周期复盘与低库存预警。

### 明确非目标
- **不做多用户账号 / RBAC / 多 Workspace 隔离**（属 P2 里程碑）。
- **不支持通过 `update_column` 修改物理 SQL 列名 `name`**（修改物理列名会破坏 QuickJS 公式、`ViewConfig`、`ref_display_col` 等引用；仅支持修改 `display_name`、列类型、选项、Stepper 与列宽）。
- **不做公开用户文档站 `website/`**（保持内部 `docs/` 与未来 `website/` 物理隔离）。
- **不做跨表事务或 DDL 回滚**（本阶段审计与回滚聚焦行级数据变更，DDL 仍通过现有事务性迁移与显式确认保护）。

---

## 2. 总体分期与依赖顺序

为避免先写完 MCP 批量工具后再回头改造所有写路径，按**底层共享底座 → MCP 协议层 → 桌面 UI → Skills 生态**四阶段推进：

```mermaid
flowchart LR
    P1["Phase 1: 行级审计与来源底座\n(migrations/0004 + crates/core)"]
    P2["Phase 2: MCP 补齐与 Token 友好化\n(crates/core + crates/mcp)"]
    P3["Phase 3: 桌面端 MCP 助手与历史回滚 UI\n(crates/app + bundle-macos.sh)"]
    P4["Phase 4: 官方 Skills 套件\n(skills/ + install script)"]
    P1 --> P2 --> P3 --> P4
```

每一阶段都可独立通过 `cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 与 `pg_integration` 验收并提交到 `main`。

---

## 3. Phase 1 — 行级变更来源审计与回滚底座

### 3.1 数据库迁移：`migrations/0004_row_audit.sql`

在 `teabloom_meta` 下新增追加写（append-only）行级审计表与通用触发器：

```sql
CREATE TABLE IF NOT EXISTS teabloom_meta.row_audit_log (
    id             BIGSERIAL PRIMARY KEY,
    table_name     TEXT NOT NULL,
    row_id         BIGINT NOT NULL,
    op             TEXT NOT NULL,        -- 'insert' | 'update' | 'delete' | 'rollback'
    actor_source   TEXT NOT NULL DEFAULT 'external', -- 'desktop' | 'mcp' | 'rollback' | 'external'
    actor_detail   TEXT,                 -- e.g. 'teabloom-app' | 'mcp:claude-code' | 'batch_write_rows'
    batch_id       UUID,                 -- 同一次批量/级联/重挂操作共享 batch_id
    row_version    BIGINT,
    before_data    JSONB,                -- 变更前完整行 JSON（含 parent_id, sort_order, 各业务列）
    after_data     JSONB,                -- 变更后完整行 JSON
    changed_fields JSONB NOT NULL DEFAULT '[]'::jsonb, -- 发生变化的字段名数组
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_row_audit_table_row
    ON teabloom_meta.row_audit_log (table_name, row_id, id DESC);
CREATE INDEX IF NOT EXISTS idx_row_audit_table_time
    ON teabloom_meta.row_audit_log (table_name, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_row_audit_batch
    ON teabloom_meta.row_audit_log (batch_id)
    WHERE batch_id IS NOT NULL;
```

**触发器采集策略（为什么用 PG Trigger + `set_config(..., true)`）**：
- 在 `teabloom_meta.audit_row_change()` 触发器中读取事务级上下文：
  - `COALESCE(NULLIF(current_setting('teabloom.actor_source', true), ''), 'external')`
  - `NULLIF(current_setting('teabloom.actor_detail', true), '')`
  - `NULLIF(current_setting('teabloom.batch_id', true), '')::uuid`
  - `COALESCE(NULLIF(current_setting('teabloom.audit_op_override', true), ''), lower(TG_OP))`（用于把回滚写入标记为 `rollback`）
- **优势**：自动覆盖 `create_row`、`update_row`、`adjust_numeric`、`move_node`、`delete_row`（含 `Cascade` 级联删除与 `Reparent` 重挂子节点）、`restore_rows` 以及新增的 `batch_write_rows`，且即使用户通过外部 SQL 工具直连 PG 修改也会被记录为 `external`，绝不会遗漏。
- **降噪规则**：
  - `UPDATE` 时对比去掉 `row_version` / `updated_at` 后的 `to_jsonb(OLD)` 与 `to_jsonb(NEW)`，计算 `changed_fields`；若无任何业务字段及 `parent_id`/`sort_order` 变化则跳过写入。
  - 当仅 `sort_order` 因兄弟节点 rebalance 变动时仍记录但归属同一 `batch_id`，UI 默认折叠或标注为顺序重排。
- **存量表补挂**：`0004_row_audit.sql` 通过 `DO $$ ... $$` 遍历 `teabloom_meta.tables`，为所有已存在的 `teabloom_data.*` 表幂等挂载 `teabloom_row_audit_trg`；同时在 `PgStore::create_table` 中为新建表挂载同一触发器。

### 3.2 `crates/core` 审计上下文与回滚语义

- **新增类型（`crates/core/src/model.rs`）**：
  - `ActorSource`: `Desktop` / `Mcp` / `Rollback` / `External`
  - `AuditContext { source: ActorSource, detail: Option<String>, batch_id: Option<Uuid> }`
  - `RowAuditEntry`：对应 `row_audit_log` 单条记录（含 `id`, `table_name`, `row_id`, `op`, `actor_source`, `actor_detail`, `batch_id`, `row_version`, `before_data`, `after_data`, `changed_fields`, `created_at`）。
  - `RollbackResult { restored_row: Option<RowData>, deleted_row_id: Option<RowId>, skipped_columns: Vec<String>, audit_entry_id: i64 }`
- **注入方式（`crates/core/src/service.rs` & `pg.rs`）**：
  - `CoreService` 持有默认 `default_actor: ActorSource`（`crates/app` 构造时设为 `ActorSource::Desktop`，`crates/mcp` 构造时设为 `ActorSource::Mcp`）。
  - `PgStore` 新增内部辅助 `begin_audited_tx(&self, ctx: &AuditContext)`，在事务首句执行 `SELECT set_config('teabloom.actor_source', $1, true), set_config('teabloom.actor_detail', $2, true), set_config('teabloom.batch_id', $3, true)`，确保事务结束自动释放，不污染连接池。
  - `PgStore::drop_table` 同时清理对应 `table_name` 的审计记录（或按策略保留——建议随 `drop_table` 清理，避免同名重建后旧审计串表）。
- **Schema 漂移安全的回滚算法（`CoreService::rollback_row_to_audit`）**：
  1. 根据 `audit_id` 读取审计记录与目标表当前最新 `TableSchema`。
  2. 在单个事务内（`actor_source = 'rollback'`，`audit_op_override = 'rollback'`）：
     - 若原操作是 `update` / `rollback` 且 `before_data` 非空：提取 `before_data` 中与当前**非公式物理列**交集的字段值（已删列计入 `skipped_columns` 不报错，类型不兼容时给出明确 `CoreError::InvalidValue`），同步恢复 `parent_id`（若旧父节点已不存在则安全降级为 `None` 并提示），更新当前行。
     - 若原操作是 `delete` 且 `before_data` 非空：复用 `restore_rows` 逻辑按原 `id` 恢复该行（同样做当前列交集与父节点存在性检查，并推进序列）。
     - 若原操作是 `insert`（即撤销新建）：检查该行是否仍存在；若存在则以 `ChildDeletePolicy::Reparent` 安全删除（防止误删后续挂到其下的子节点）。
  3. 审计日志保持追加写，本次回滚本身产生一条 `op = 'rollback'` 新记录，可再次撤销。
- **查询 API**：
  - `CoreService::list_row_history(table, row_id, limit, offset)`
  - `CoreService::list_table_recent_audit(table, actor_filter, limit)`（供后续 MCP 或批量回滚使用）

---

## 4. Phase 2 — MCP 工具补齐与 Token 友好化

### 4.1 拆分 `crates/mcp/src/` 模块结构
当前 `crates/mcp/src/main.rs` 已近 1,000 行，工具数将从 14 个增至 22 个，先按职责拆分为清晰模块：
- `crates/mcp/src/main.rs`：CLI 参数解析、配置加载、日志初始化（严格写 `stderr`）与入口分发
- `crates/mcp/src/http.rs`：Streamable HTTP 服务与恒定时间 Bearer Token 校验
- `crates/mcp/src/params.rs`：全部 MCP 工具的 `Deserialize + JsonSchema` 入参定义
- `crates/mcp/src/server.rs`：`TeabloomMcpServer`、`#[tool_router]` 实现与错误映射

### 4.2 新增与补齐的 MCP 工具（共 +8 个，总计 22 个）

| 类别 | 工具名 | 说明与关键细节 |
|---|---|---|
| 多视图 CRUD | `list_views` | 返回指定表的所有保存视图（`id`, `name`, `view_type`, `config`, `position`），复用 `CoreService::list_views` |
| 多视图 CRUD | `create_view` | 创建 `tree_grid` / `grid` 视图并持久化 `ViewConfig`（`filter_query`, `sort`, `hidden_columns`, `column_order`） |
| 多视图 CRUD | `update_view` | 按 `view_id` 局部更新 `name` / `view_type` / `config` |
| 多视图 CRUD | `delete_view` | 按 `view_id` 删除视图（沿用 `PgStore` 已有的「禁止删除最后一个视图」守卫） |
| Schema 补齐 | `update_column` | 封装 `CoreService::update_column`，支持局部修改 `display_name`、`col_type`（物理列安全类型转换）、`options`（choices/unit/stepper/ref）、`width_px` |
| Schema 补齐 | `update_table_meta` | 局部更新 `display_name` 和/或 `tree_enabled`（两字段均为 `Option`，省略字段保持原值，避免误覆盖） |
| 批量事务写入 | `batch_write_rows` | **单 PG 事务**执行最多 200 条有序行操作（见 4.3），共享同一个 `batch_id` 审计批次 |
| 审计查询 | `list_row_history` | 查询单行（或整表最近）的变更审计记录，方便 Agent 了解历史上下文 |

> 说明：MCP 侧仅暴露只读 `list_row_history`，不暴露行级回滚工具；一键回滚由桌面端详情面板人工触发。

### 4.3 `batch_write_rows` 事务模型与 `client_ref` 父子树一次建树

解决 Agent 建 Todo 树 / 迁移数据时“先插父行拿 ID → 再循环插子行”的高延迟与半成品脏数据问题：

- 入参：`{ table: String, ops: Vec<BatchRowOp> }`（上限 200 条，超限返回 `invalid_params`）。
- 支持 5 种操作（tagged enum `op`）：
  1. `create`：`{ op: "create", client_ref?: String, parent_id?: i64, parent_ref?: String, sort_order?: f64, values: Map }`
     - `parent_ref` 引用同批次中**前面**某条 `create` 的 `client_ref`，在事务内解析为真实 `RowId`；若 `client_ref` 重复、引用未定义或同时传 `parent_id` 与 `parent_ref`，立即报错回滚。
  2. `update`：`{ op: "update", id?: i64, client_ref?: String, expected_row_version?: i64, patch: Map }`
  3. `delete`：`{ op: "delete", id: i64, child_policy: "reject" | "reparent" | "cascade" }`
  4. `move_node`：`{ op: "move_node", id?: i64, client_ref?: String, new_parent_id?: i64, new_parent_ref?: String, new_sort_order?: f64 }`
  5. `adjust_numeric`：`{ op: "adjust_numeric", id?: i64, client_ref?: String, column: String, delta: f64, min_value?: f64, max_value?: f64 }`
- 返回：`{ table, batch_id, applied_count, ref_map: { "<client_ref>": <row_id> }, results: [...] }`。任意一条失败则整批事务回滚，返回失败步骤下标 `op_index` 与原因。

### 4.4 `query_rows` / `get_tree` Token 友好化与筛选器修复

1. **列投影（Projection）**：
   - `query_rows` 与 `get_tree` 新增 `columns: Option<Vec<String>>`。
   - 指定 `columns` 时，先按 `TableSchema` 校验每个列名存在（不存在返回 `CoreError::UnknownColumn`），返回结果 `values` 仅包含所选列；若所选列中不含任何公式列，自动跳过公式求值（进一步降延迟）。
2. **紧凑输出与空值裁剪**：
   - `query_rows` 与 `get_tree` 新增 `omit_nulls: bool`（默认 `false` 保持向后兼容，或由 Skills/Agent 显式传 `true` 省略 `null` 字段）。
   - MCP 层 `json_ok` 对行列表/树查询改为 `serde_json::to_string`（紧凑 JSON），去掉无意义的缩进换行，典型查询可减少 ~35–45% Token 消耗。
3. **修复并增强 `crates/core/src/service.rs` 现有结构化筛选器**：
   - **修复未知列静默匹配**：`row_matches_structured_filters` 改为先校验所有 filter key（允许系统键 `parent_id`、`id` 及 schema 中的列名），未知列直接返回 `CoreError::UnknownColumn`。
   - **修复 `eq` / `ne` 语义**：字符串简写 `{"col": "foo"}` 保持现有行为，但显式操作符 `{"eq": "Done"}` / `{"ne": "Done"}` 必须做**精确相等匹配**（而非当前递归进入 `String` 导致的子串 `.contains()` 误匹配）。
   - **补齐高频操作符**：
     - `in` / `not_in`（JSON 数组，适合 `status: {"in": ["Todo", "In Progress"]}`）
     - `is_null`: `true | false`
     - `starts_with` / `contains`（大小写不敏感）
     - `gt` / `gte` / `lt` / `lte` 同时支持数值与 `ColType::Date`（`YYYY-MM-DD` 比较，直接支撑逾期任务筛选）
   - 可选 `view_id: Option<i64>`：传入时自动复用该视图保存的 `sort`、非空 `filter_query` 及可见列（当 `columns` 未显式覆盖时）。
4. **更新 MCP `ServerInfo.instructions`**：
   - 简要告知 Agent 推荐工作流（优先 `list_tables` → `describe_table` → 带 `columns` + `filters` 的 `query_rows`，批量建树优先 `batch_write_rows`）。

---

## 5. Phase 3 — 桌面端 UI：MCP 配置助手 & 行级历史回滚

### 5.1 设置页新增 MCP 分栏（`crates/app/src/workspace/settings.rs`）

- 在 `crates/app/src/sheets.rs` 的 `SettingsSection` 中新增 `SettingsSection::Mcp`（排在 `Database` 之后、`Workspace` 之前），侧边导航图标使用已在 `AppIconAssets` 注册的 `IconName::Terminal` 或新注册 `IconName::Plug` / `IconName::Bot`（同步补齐 `main.rs` 资产测试与 `i18n.rs` 中英文文案）。
- **可执行路径自动解析**：
  1. 优先检查当前进程同级目录 `std::env::current_exe().with_file_name("teabloom-mcp")`（覆盖 `cargo run` 的 `target/{debug,release}/` 与打包后的 `Teabloom.app/Contents/MacOS/teabloom-mcp`）。
  2. 其次探测 `PATH` 中的 `teabloom-mcp`。
  3. 回退展示占位命令 `teabloom-mcp` 并标注「未检测到二进制，需先构建或打包」。
  4. 提供「测试可执行文件」按钮：通过 `TokioBridge` 后台异步执行 `teabloom-mcp --version`（绝不阻塞 GPUI 线程），回显版本号或错误提示。
- **一键复制配置卡片**（通过 `cx.write_to_clipboard` 复制并展示已复制反馈）：
  - **Delta / Claude Code（推荐 `stdio`）**：
    - 一键复制 CLI 命令：`claude mcp add --transport stdio teabloom -- <resolved_path>`
    - 一键复制标准 JSON `mcpServers` 片段（默认不写 `env.DATABASE_URL`，直接复用 `~/.config/teabloom/config.toml`，**严禁将明文密码写入复制片段**）。
  - **Cursor（`stdio`）**：一键复制 `.cursor/mcp.json` 片段。
  - **远程 / 常驻服务（`--http` Streamable HTTP）**：
    - 启动命令：`TEABLOOM_MCP_TOKEN=<YOUR_TOKEN> <resolved_path> --http 127.0.0.1:8787`
    - 客户端 URL（`http://127.0.0.1:8787/mcp`）与 `Authorization: Bearer <YOUR_TOKEN>` 示例片段。
- **macOS 打包同步（`scripts/bundle-macos.sh`）**：
  - 同时 `cargo build --release -p teabloom-mcp` 并复制到 `Teabloom.app/Contents/MacOS/teabloom-mcp`，保证从 `.app` 启动时路径探测器直接命中。

### 5.2 右侧详情面板：行级变更历史与一键回滚（`crates/app/src/panels/detail_card.rs`）

- 在 `DetailCardPanel` 顶部增加轻量的两段切换：**字段（Fields） / 历史（History）**（无多余装饰，沿用 Deep Tea Moss 主题色板）。
- **非阻塞加载与自动刷新**：
  - 选中行变化、切到 History 页签、或收到 `LISTEN/NOTIFY` 导致当前行 `row_version` 递增时，通过 `TokioBridge` 后台调用 `CoreService::list_row_history(table, row_id, 50, 0)`。
  - 缓存键为 `(table_name, row_id, row_version)`，避免渲染期间重复查询。
  - Demo / 离线只读模式下展示清晰说明（历史记录需连接 PostgreSQL，只读模式禁用回滚按钮）。
- **每条历史卡片展示内容**：
  - 来源徽标：`MCP AI`（带 `actor_detail` 提示） / `桌面手动` / `回滚` / `外部 SQL`
  - 操作类型 + 精简字段 diff（例如 `status: Todo → Done`、`stock: 12 → 9`、`parent_id: #1 → #4`）
  - 时间戳与同批次标记（`batch_id` 短前缀，方便识别 AI 一次批量改了哪些字段）
  - **「回滚到此状态」按钮**：调用 `WorkspaceView::rollback_audit_entry(audit_id)`，在后台事务内执行 `CoreService::rollback_row_to_audit`，成功后刷新当前表快照、重新求值公式、更新历史列表并弹出轻量提示（若存在已删除列则提示跳过列清单）。

---

## 6. Phase 4 — 官方 Teabloom Skills 套件

### 6.1 目录位置与便携规范
遵循 `AGENTS.md`（不与单一工具绑定、不触碰预留的 `website/`），在仓库根目录创建 `skills/`，每个 Skill 遵循标准 `SKILL.md` Frontmatter 规范（Delta / Claude Code / Codex / Cursor 均可直接加载），附带 `scripts/install-skills.sh` 支持一键软链安装到 `~/.claude/skills/` 或 `~/.agents/skills/`：

| Skill 目录名 | 目标场景 | 核心编排的 MCP 工具 |
|---|---|---|
| `skills/teabloom-schema-modeling/` | 自然语言需求 → 表结构设计与多视图创建（判断 TreeGrid vs Flat、单选色彩、`reference` 关联与常用视图） | `list_tables`, `describe_table`, `create_table`, `add_column`, `update_column`, `create_view` |
| `skills/teabloom-formula-authoring/` | QuickJS 公式编写、树形 `children` 自底向上汇总、跨表 `ref()` 查询及 `#ERR`/`#CYCLE`/`#REF`/`#TIMEOUT` 排错（引用真实内置函数：`sum`, `count`, `avg`, `min`, `max`, `round`, `clamp`, `daysBetween`, `formatDate`） | `describe_table`, `upsert_formula_column`, `query_rows`, `get_tree` |
| `skills/teabloom-data-migration/` | 将 CSV / Markdown 表格 / Grist 导出数据迁移入 Teabloom，自动推断列类型、处理父子层级映射并分批事务写入 | `create_table`, `batch_write_rows`, `upsert_formula_column` |
| `skills/teabloom-todo-tree-capture/` | 把一段杂乱的会议纪要/脑暴文字拆解为带优先级、截止日期与进度汇总公式的父子 Todo 树，通过 `parent_ref` 单事务原子入库 | `describe_table`, `batch_write_rows`, `get_tree` |
| `skills/teabloom-ops-digest/` | 周期性复盘与低库存/逾期任务预警汇总（使用 `columns` 投影 + `filters` 日期/数值范围筛选，最小化 Token 消耗） | `list_tables`, `query_rows`, `get_tree` |

每个 `SKILL.md` 均包含：适用触发条件、操作前检查（先读 Schema 再写）、安全约束（高危删除先确认、优先批量事务、写入后用投影查询复核）与 1–2 个简洁示例。

---

## 7. 验证门禁与测试清单

每阶段合入前必须全部通过：

1. **静态检查与单元测试**：
   ```bash
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   ```
   - `crates/core` 单测：新增筛选操作符（`eq` 精确匹配 vs 字符串简写、`ne`、`in`、`not_in`、`is_null`、日期 `gt`/`lte`、未知列报错）、列投影裁剪、`batch_write_rows` `client_ref` 校验。
   - `crates/mcp` 单测：新参数反序列化与边界校验、紧凑 JSON 输出、CLI 与 HTTP 鉴权回归测试。
   - `crates/app` 单测：`TeabloomAssets` 图标全覆盖、中英文 `i18n` 完整性、MCP 配置片段生成绝不含明文凭据测试。
2. **真实 PostgreSQL 集成测试（`crates/core/tests/pg_integration.rs`）**：
   - `migration 0004` 幂等性（含对已有业务表补挂审计触发器）
   - 桌面 vs MCP `ActorSource` 审计归因正确性 + `Cascade` 删除 / `adjust_numeric` 自动记账
   - `batch_write_rows` 使用 `client_ref` / `parent_ref` 单事务建 3 层树 + 中途失败全量回滚验证
   - `rollback_row_to_audit` 覆盖 `update` / `delete` / `insert` 三种回滚路径，以及**列已被删除（Schema 漂移）**与**旧父节点已删除**的边界降级验证
   - 视图 CRUD + 禁止删最后一个视图回归验证
3. **文档同步**：
   - 每完成一项，在同笔 commit 勾选 [docs/roadmap.md](../roadmap.md) 对应条目；全部交付后将 `row_audit_log`、`batch_write_rows` 及新 MCP 工具收口回 [docs/design.md](../design.md) 与 [AGENTS.md](../../AGENTS.md)。

---

## 8. 已确认决策

1. **MCP 侧回滚权限**：仅桌面端详情面板提供一键回滚，MCP 侧不暴露回滚工具，仅提供只读 `list_row_history`。
2. **`query_rows` / `get_tree` 的 `omit_nulls` 默认值**：默认 `false` 保持向后兼容；Skills 模板中显式传 `omit_nulls: true` + `columns` 以节省 Token。
3. **审计日志保留策略**：Phase 1 不做自动定时裁剪，仅在 `drop_table` 时清理对应已删除表的审计记录。
