# Teabloom 技术设计文档

> **定位**：基于 Rust + GPUI 的原生高性能结构化数据表格与树状表格工具，面向 Todo、仓储管理等日常结构化数据场景。以 **PostgreSQL** 为中心数据引擎，内置 **QuickJS 共享公式引擎**、**原生 TreeGrid**、**多组件联动工作区** 与 **一等公民 MCP Server**。

---

## 1. 设计目标与非目标

### 核心目标
1. **原生极限性能**：冷启动 < 500 ms，数万行树状数据滚动、折叠、筛选保持 60/120 fps，UI 线程绝不阻塞在数据库网络往返上。
2. **原生 TreeGrid（树状表格）**：支持任意表开启父子层级（`parent_id`）、节点展开/折叠、过滤时保留祖先上下文、以及自底向上的父节点公式汇总（如子任务进度、货位/BOM 库存汇总）。
3. **解决并发写竞争**：以 PostgreSQL 为唯一事实来源，通过行版本乐观锁与数值原子增减彻底解决多端编辑与库存扣减冲突，并借助 `LISTEN/NOTIFY` 实现多端与 AI Agent 变更实时刷新。
4. **GUI 与 MCP 共享核心引擎**：公式求值、防环校验、元数据管理全部下沉到 `crates/core`，保证桌面客户端和 AI Agent 看到的 Schema、树结构与公式计算结果完全一致。
5. **面向扩展的架构边界**：核心高频视图用纯 Rust 编写，早期预留 `WidgetFactory` / `CommandHandler` 抽象边界，后续平滑接入 `gpui-shell`（QuickJS）承载自定义小组件与插件。

### 明确非目标（避免范围失控）
- 不兼容 `.grist` 文件格式与 Grist Python 公式运行时（历史数据通过独立外部脚本迁移）。
- 不做离线文件同步（如 Syncthing / SQLite 双写合并），以直连 PostgreSQL 保证强一致性。
- V0.1–V0.2 不做浏览器 Web/WASM 适配与多人细粒度 RBAC 权限系统。

---

## 2. 整体架构与 Cargo Workspace 划分

项目采用 **3-Crate Cargo Workspace** 结构，核心业务逻辑与 UI、传输协议解耦：

```mermaid
flowchart TD
    PG["PostgreSQL (teabloom_meta + teabloom_data + LISTEN/NOTIFY)"]
    Core["crates/core (Storage / Snapshot / TreeIndex / QuickJS Formula Engine)"]
    App["crates/app (GPUI + gpui-kit Desktop UI)"]
    Mcp["crates/mcp (rmcp Server: stdio / Streamable HTTP)"]
    Agent["AI Agents (Delta / Claude Code)"]
    Plugin["Future V0.3: gpui-shell JS Plugins"]

    App --> Core
    Mcp --> Core
    Agent --> Mcp
    Core --> PG
    PG -- "LISTEN/NOTIFY (lightweight invalidation)" --> Core
    Plugin -. "WidgetFactory / CommandHandler" .-> App
```

### 目录规划

```text
teabloom/
├── Cargo.toml                  # Workspace 定义 + dev profile 渲染优化
├── docs/
│   └── design.md               # 本文档
├── migrations/                 # sqlx PostgreSQL 元数据表迁移脚本
└── crates/
    ├── core/                   # 领域模型、PG 访问层、内存快照、TreeIndex、QuickJS 公式引擎
    ├── app/                    # GPUI 桌面应用（TreeGrid、内联编辑、DockArea、联动通道）
    └── mcp/                    # 基于 rmcp 的独立 MCP Server 二进制
```

### 核心依赖选型基线

| 领域 | Crate | 目标版本 | 说明 |
| :--- | :--- | :--- | :--- |
| UI 框架与组件库 | `gpui-kit` | `1.0.x` | 统一 re-export 上游 GPUI（`gpui = 0.3.0`）、`gpui-base`、`DataTable`、`DockArea` 等组件 |
| 数据库访问 | `sqlx` | `0.8.x` | 异步 PostgreSQL 驱动、连接池、`PgListener`、迁移管理 |
| 公式引擎 | `rquickjs` | `0.15.x` | 嵌入式 QuickJS，与未来 `gpui-shell` 统一 JS 运行时 |
| MCP Server | `rmcp` | `3.12.x` | 官方 Rust MCP SDK（Tokio + `#[tool]` 宏，支持 `stdio` 与 `StreamableHttpService`） |
| 异步运行时 | `tokio` | `1.x` | 驱动 `sqlx`、`PgListener`、`rmcp` 与后台任务 |

> **编译期性能约定**：在根 `Cargo.toml` 的 `[profile.dev.package.*]` 中为 `gpui` / `gpui-component` / `gpui-base` 开启 `opt-level = 2`，避免 debug 模式下文本排版与布局计算卡顿，同时保持业务 crate 2–5 秒级增量编译。

---

## 3. PostgreSQL 数据模型与并发控制

### 3.1 Schema 隔离策略

为了兼顾「标准 SQL 可直接查询/外部脚本好迁移」与「元信息整洁」，数据库分为两个 Schema：

- **`teabloom_meta`**：存放系统元数据（表注册信息、列类型、公式代码、视图、页面布局与组件联动规则）。
- **`teabloom_data`**：存放用户的真实强类型业务表（每张逻辑表对应一张物理表，支持直接用 psql / BI / 迁移脚本访问）。

### 3.2 元数据表结构（`teabloom_meta`）

```sql
CREATE SCHEMA IF NOT EXISTS teabloom_meta;
CREATE SCHEMA IF NOT EXISTS teabloom_data;

-- 1. 逻辑表注册
CREATE TABLE teabloom_meta.tables (
    id              BIGSERIAL PRIMARY KEY,
    name            TEXT NOT NULL UNIQUE,      -- 物理表名，白名单校验 ^[a-z][a-z0-9_]{0,62}$
    display_name    TEXT NOT NULL,
    tree_enabled    BOOLEAN NOT NULL DEFAULT FALSE,
    primary_col_id  BIGINT,                    -- 树视图缩进与引用展示列
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- 2. 列定义与公式配置
CREATE TABLE teabloom_meta.columns (
    id              BIGSERIAL PRIMARY KEY,
    table_id        BIGINT NOT NULL REFERENCES teabloom_meta.tables(id) ON DELETE CASCADE,
    name            TEXT NOT NULL,             -- 物理列名（公式列与系统时间戳投影列为逻辑标识）
    display_name    TEXT NOT NULL,
    col_type        TEXT NOT NULL,             -- text|url|number|integer|boolean|date|created_at|updated_at|single_select|multi_select|reference|formula
    is_formula      BOOLEAN NOT NULL DEFAULT FALSE,
    formula_expr    TEXT,                      -- QuickJS 表达式 / 函数体
    formula_version INT NOT NULL DEFAULT 1,    -- 修改公式时自增，用于精确失效缓存
    options_json    JSONB NOT NULL DEFAULT '{}'::jsonb, -- 下拉枚举、外键目标表、数字精度等
    width_px        REAL NOT NULL DEFAULT 160,
    position        INT NOT NULL,
    UNIQUE (table_id, name)
);

-- 3. 视图配置（筛选、排序、列可见性/冻结列、默认展开层级）
CREATE TABLE teabloom_meta.views (
    id              BIGSERIAL PRIMARY KEY,
    table_id        BIGINT NOT NULL REFERENCES teabloom_meta.tables(id) ON DELETE CASCADE,
    name            TEXT NOT NULL,
    view_type       TEXT NOT NULL,             -- grid | tree_grid | detail_card | summary_bar
    config_json     JSONB NOT NULL DEFAULT '{}'::jsonb
);

-- 4. 工作区页面与 DockArea 布局持久化
CREATE TABLE teabloom_meta.pages (
    id              BIGSERIAL PRIMARY KEY,
    name            TEXT NOT NULL,
    dock_state_json JSONB NOT NULL DEFAULT '{}'::jsonb, -- gpui-kit DockAreaState 序列化 JSON
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- 5. 多组件联动规则
CREATE TABLE teabloom_meta.widget_links (
    id                  BIGSERIAL PRIMARY KEY,
    page_id             BIGINT NOT NULL REFERENCES teabloom_meta.pages(id) ON DELETE CASCADE,
    source_widget_id    TEXT NOT NULL,
    target_widget_id    TEXT NOT NULL,
    link_kind           TEXT NOT NULL,         -- detail_of_selected | filter_by_foreign_key
    target_column_name  TEXT                   -- filter_by_foreign_key 时指定过滤列
);
```

### 3.3 用户业务表标准系统列

通过 Teabloom 创建的每张 `teabloom_data.<table_name>` 自动包含以下系统列：

```sql
id          BIGSERIAL PRIMARY KEY,
parent_id   BIGINT REFERENCES teabloom_data.<table_name>(id) ON DELETE RESTRICT, -- 树表开启
sort_order  DOUBLE PRECISION NOT NULL DEFAULT 0, -- 同级节点排序键（稀疏浮点数，重排时取中值）
row_version BIGINT NOT NULL DEFAULT 1,           -- 乐观锁版本号
created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
```

- **同级排序（`sort_order`）**：拖拽或插入节点时取前后相邻节点 `sort_order` 的中点；当精度接近下限（差值 `< 1e-9`）时，仅对当前同一 `parent_id` 下的兄弟节点做一次事务内等距重排（`1000.0, 2000.0, ...`），避免全表重算。
- **实用列类型（`url` 与虚拟系统时间戳 `created_at` / `updated_at`）**：
  - `ColType::Url` 复用物理 `TEXT` 列与 `CellValue::Text`，在 `crates/core` 单点执行协议白名单（仅 `http`/`https`/`mailto`，拒绝 `javascript:`/`file:`/`data:` 等危险 scheme 与控制字符；无 scheme 域名自动补全 `https://`），桌面端触发 `cx.open_url` 前经 `is_safe_url` 二次拦截；与 `ColType::Text` 支持元数据级无损互转。
  - `ColType::CreatedAt` / `ColType::UpdatedAt` 为零 DB Migration 的虚拟只读投影列：仅写入 `teabloom_meta.columns`，`create_table` / `add_column` / `drop_column` 跳过 `teabloom_data.*` DDL，读取时直接将每张物理表已有的 `created_at` / `updated_at` 投影为 `CellValue::Timestamp(DateTime<Utc>)`；MCP/CSV/JSON/QuickJS 统一输出 RFC 3339 UTC，桌面端按本机时区格式化展示（单元格 `YYYY-MM-DD HH:mm`，Tooltip/DetailCard 含秒与时区偏移），全写路径与 `DemoInMemory` 自动维护且严格禁止显式写入与类型互转。

### 3.4 并发写竞争解决策略

针对 Todo 多端编辑与仓储库存扣减两类写操作，提供两条明确路径：

1. **常规字段编辑 → 行级乐观锁（Optimistic Locking）**
   ```sql
   UPDATE teabloom_data.todos
   SET title = $1, status = $2, row_version = row_version + 1, updated_at = now()
   WHERE id = $3 AND row_version = $4
   RETURNING *;
   ```
   - 若影响行数为 `0`：说明记录已被其他设备或 MCP Agent 修改，返回 `CoreError::VersionConflict { current_row }`，UI 回滚该单元格乐观值并弹出冲突提示（允许「刷新覆盖」或「强制提交」）。

2. **库存/计数变更 → 原子增量更新（Atomic Delta）**
   ```sql
   UPDATE teabloom_data.inventory
   SET qty = qty + $1, row_version = row_version + 1, updated_at = now()
   WHERE id = $2 AND ($3::double precision IS NULL OR qty + $1 >= $3)
   RETURNING *;
   ```
   - 多个客户端或 MCP Agent 并发扣减同一 SKU 时，PostgreSQL 行锁保证增量严格串行生效，绝不发生「读旧值-减法-覆写」导致的丢更新；`min_value`（如 `0`）由数据库条件直接兜底防超扣。

### 3.5 实时刷新机制（`LISTEN/NOTIFY`）

在每张用户业务表上挂载同一个通用触发器函数：

```sql
CREATE OR REPLACE FUNCTION teabloom_meta.notify_row_change() RETURNS trigger AS $$
DECLARE
    payload JSONB;
    rec_id  BIGINT;
    rec_ver BIGINT;
BEGIN
    IF TG_OP = 'DELETE' THEN
        rec_id  := OLD.id;
        rec_ver := OLD.row_version;
    ELSE
        rec_id  := NEW.id;
        rec_ver := NEW.row_version;
    END IF;

    payload := jsonb_build_object(
        'table', TG_TABLE_NAME,
        'op',    left(TG_OP, 1), -- I | U | D
        'id',    rec_id,
        'ver',   rec_ver
    );
    PERFORM pg_notify('teabloom_changes', payload::text);
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;
```

- **为什么只发轻量元数据而不发整行 JSON**：PostgreSQL `pg_notify` 负载上限为 **8,000 字节**，长文本字段会直接导致触发器报错。仅发 `{table, op, id, ver}`（约 70 字节）绝对安全。
- **消费端合并策略**：`crates/core` 维护单条 `PgListener` 长连接，收到通知后做短窗口批合并（如 16 ms），跳过本客户端已应用的同版本号变更，对其余 `id` 发起一次 `WHERE id = ANY($1)` 批量回查并 patch 内存快照。若 `PgListener` 断线重连，则对当前打开的表触发一次全量快照重拉。

### 3.6 动态 DDL 与 SQL 注入防护

- 所有物理表名、列名必须通过严格正则白名单 `^[a-z][a-z0-9_]{0,62}$` 且不得与系统保留列名冲突。
- 运行时拼接动态 SQL 前，所有标识符均从已加载的 `teabloom_meta` 缓存查验存在性，并使用双引号安全转义（禁止直接将用户输入拼入 SQL 片段）。
- 建表、加列、改类型、删列等操作将 `teabloom_data` DDL 与 `teabloom_meta` 写入包裹在**单个 PostgreSQL 事务**中，确保元数据与物理表永远不会出现半成功漂移。

### 3.7 行级变更审计与 Schema 漂移安全回滚（`migrations/0004_row_audit.sql`）

- **`teabloom_meta.row_audit_log`**：追加写审计表，记录 `table_name`、`row_id`、`op`（`insert` / `update` / `delete` / `rollback`）、`actor_source`（`desktop` / `mcp` / `rollback` / `external`）、`actor_detail`、`batch_id`、`changed_fields`、`before_data`、`after_data`、`created_at`。
- **触发器自动捕获与事务局部归因**：所有业务表挂载 `teabloom_meta.audit_row_change()` `AFTER INSERT OR UPDATE OR DELETE` 触发器，通过 `current_setting('teabloom.*', true)` 读取事务局部 `set_config(..., true)` 上下文；`PgStore` 持有 `default_audit: AuditContext`（桌面端为 `Desktop`，MCP 端为 `Mcp`，外部直连 `psql` 自动落为 `External`）。表被 `drop_table` 删除时清理对应审计记录，不做自动定时裁剪。
- **单行回滚（`rollback_row_to_audit`）**：仅由桌面端 `DetailCardPanel` 调用（MCP 侧仅只读 `list_row_history`）。回滚在单事务内与当前 `TableSchema` 取交集，跳过已删除/不兼容列并上报 `skipped_columns`，对旧 `parent_id` 缺失或成环自动重置到根节点（`parent_reset_to_root`），支持恢复已更新行、按原 ID 重建已删除行（并推进序列）以及清理误插入行（`ChildDeletePolicy::Reparent`），自身再落一条 `op = 'rollback'` 审计记录。

---

## 4. TreeGrid 内存数据结构与 GPUI 渲染（`crates/app`）

### 4.1 内存快照与 `TreeIndex`

打开一张表时，`crates/core` 加载全表行数据到内存快照（面向个人 Todo/仓储几千到十万行量级，10 万行中等宽表内存约几十 MB），所有滚动、排序、展开/折叠和本地筛选均在内存中以微秒级完成：

```rust
pub type RowId = i64;
pub type ColId = i64;

pub struct TableSnapshot {
    pub schema: TableSchema,
    pub rows: HashMap<RowId, RowData>,               // 原始列值 + row_version + parent_id + sort_order
    pub computed: HashMap<(RowId, ColId), CellValue>,// QuickJS 公式结果缓存
    pub tree: TreeIndex,
}

pub struct TreeIndex {
    pub children_by_parent: HashMap<Option<RowId>, Vec<RowId>>, // 已按当前排序规则排好序
    pub expanded: HashSet<RowId>,
    pub visible_rows: Vec<VisibleRow>,               // 扁平化视图，直接喂给 DataTable
}

pub struct VisibleRow {
    pub row_id: RowId,
    pub depth: u16,
    pub has_children: bool,
    pub is_expanded: bool,
    pub is_context_ancestor: bool, // 仅因后代命中筛选而被保留的上下文祖先节点
}
```

### 4.2 树状交互的关键边界设计

1. **筛选保留祖先上下文（Filter-with-Ancestors）**
   - 当用户输入筛选条件（如 `status == 'Doing'` 或关键字搜索）时，先计算命中集合 `matched: HashSet<RowId>`，再向上收集所有命中节点的祖先链 `ancestors`。
   - 扁平化遍历时保留 `matched ∪ ancestors`，其中属于 `ancestors \ matched` 的行标记 `is_context_ancestor = true`（UI 中降低透明度显示，且自动临时展开），保证层级归属清晰可见。
2. **防环校验（Cycle Prevention）**
   - 移动节点 `move_node(row_id, new_parent_id, new_sort_order)` 时：
     - 先在 `TreeIndex` 中沿 `new_parent_id` 向上回溯至根，若遇到 `row_id` 立即拒绝；
     - 写入 PostgreSQL 的同一事务内，先锁定相关行并用递归 CTE 二次验证无环再执行 `UPDATE`，防止并发修改成环。
3. **删除父节点策略**
   - 物理外键默认 `ON DELETE RESTRICT`，由应用层显式要求选择 `child_policy`：`reject`（有子节点拒绝删除）、`reparent`（子节点上移至祖父节点）、`cascade`（递归删除整棵子树）。

### 4.3 `gpui-kit` `DataTable` 集成与内联编辑状态机

基于 `gpui-kit` `0.12.x` 的 `DataTable` API（[DataTable 文档](https://gpui-kit.com/docs/components/data-table.md)）：

- **`TreeGridDelegate` 实现 `TableDelegate`**：
  - `rows_count(&self, _cx)` 返回 `snapshot.tree.visible_rows.len()`。
  - `columns_count` / `column(col_ix, _cx)` 由 `TableSchema` 与当前视图配置生成，支持 `.fixed_left()`、`.resizable(true)`（`TableState` 设为 `.sortable(false)`，禁用左键点击列头触发排序防误触，排序统一由列头右键菜单与工具栏「排序」面板控制，列头仅保留只读排序方向与优先级角标 `↑`/`↓`/`↑1`/`↓2`）。
  - `render_td(row_ix, col_ix, window, cx)`：
    - **第 0 列（主列）**：绘制 `depth * 16px` 缩进、展开/折叠三角图标（点击仅切换 `expanded` 并重算 `visible_rows`，不访问数据库），随后渲染单元格内容。
    - **公式列**：只读渲染计算值（错误态显示红色 badge `#ERR` / `#TIMEOUT`，悬浮展示详细报错）。
    - **普通列**：当 `cx.entity().read(cx).selected_cell() == Some((row_ix, col_ix))` 且 `active_edit` 命中该格时，渲染对应类型的内联编辑器，否则渲染轻量静态展示元素。
  - `perform_sort(col_ix, sort, window, cx)`：显式空操作（禁止表头左键点击触发排序）；通过列头右键菜单或工具栏「排序」面板变更排序时，仅在每个 `parent_id` 兄弟分组内做同级排序并重建 `visible_rows`，保持父子层级不被打散。
  - `cell_label(row_ix, col_ix, _cx)`：返回纯文本以支持无障碍与复制。

- **单元格内联编辑状态机**：

```rust
pub struct ActiveEdit {
    pub row_id: RowId,
    pub col_id: ColId,
    pub original_value: CellValue,
    pub editor: CellEditorState, // Text(Entity<InputState>) | Select(...) | Date(...) | RefPicker(...)
    pub is_ime_composing: bool,
}
```

| 交互事件 | 行为 |
| :--- | :--- |
| 单击单元格 | 仅选中（`TableState::cell_selectable(true)`），方向键/`Tab` 高速移动焦点 |
| `TableEvent::DoubleClickedCell` / 按 `Enter` / 键入可打印字符 | 进入编辑态，初始化并 focus 对应列类型的编辑器；Checkbox 列支持空格直接翻转并提交 |
| `Enter` / 失焦（且 `!is_ime_composing`） | 校验类型 → 乐观更新 `TableSnapshot` → 异步发起 PG 乐观锁 `UPDATE` → 退出编辑态 |
| 中文 IME 组合输入中按 `Enter` | 仅确认输入法候选词，**不触发**单元格提交（避免 CJK 误提交） |
| `Esc` | 丢弃草稿、恢复 `original_value` 并退出编辑态，焦点归还表格 |

### 4.4 细粒度 GPUI 响应式隔离

为避免 `cx.notify()` 引起整页重绘，前端状态拆分为三类独立 `Entity`：

1. **`TableStore`（每张打开的表一个实体）**：持有 `TableSnapshot`、接收后台 `PgListener` patch 与公式增量更新，仅通知绑定到该表的组件。
2. **`SelectionChannel`（每页共享的轻量路由实体）**：仅保存 `HashMap<WidgetId, Option<RowId>>`。主表切换选中行时只通知 `SelectionChannel`，仅订阅了该 `source_widget_id` 的详情卡片或关联子表局部重绘。
3. **`WorkspaceShell` / `DockArea`**：只管理窗口壳与分屏布局，不持有表行数据。

---

## 5. 共享 QuickJS 公式引擎（`crates/core`）

### 5.1 公式模型与上下文 API

每条公式绑定在 `teabloom_meta.columns` 的公式列上，采用标准 JavaScript 表达式（或带 `return` 的多行语句），在沙箱内以只读视图方式访问数据：

```js
// 示例 1：行内计算（仓储库存货值）
row.qty * row.unit_price

// 示例 2：树状自底向上汇总（Todo 父任务完成率）
children.length === 0
  ? (row.done ? 100 : 0)
  : Math.round(sum(children.map(c => c.progress)) / children.length)

// 示例 3：仓储货位 / BOM 递归总库存
(row.qty ?? 0) + sum(children.map(c => c.total_qty))

// 示例 4：跨表外键引用
ref("supplier_id")?.name ?? "未指定"
```

- **内置只读全局变量**（函数签名 `(row, children, parent, ref, descendants)`）：
  - `row`：当前行原始列 + 拓扑上游已求值的公式列。
  - `children`：直接子节点数组（每个子节点已包含其自身计算完成的公式列值）。
  - `parent`：父节点原始列（为避免上下双向依赖成环，`parent` 仅暴露非树汇总列，排除引用 `children` 或 `descendants` 的列）。
  - `ref(colName)`：按外键列同步查询已加载目标表的对应行（只读）。
  - `descendants`：只读先序 DFS 扁平数组，包含当前节点子树下全部后代（严格不含 `row` 自身；叶子节点或非树表恒为 `[]`），按 `(sort_order ASC, id ASC)` 规范排序，每个元素附带只读树元字段 `_depth`（相对深度，直接子节点为 `1`）与 `_is_leaf`（是否叶子节点）；内置环防护与护栏上限（深度 > `64` 或单行后代 > `10,000` 时显式返回 `#ERR` 并提示改用 `children` 逐层汇总）。
  - **三类公式统一收口于唯一 QuickJS `FormulaEngine`**（已移除独立纯 Rust 表达式求值器，避免语义分叉）：
    1. **虚拟公式列（`ColType::Formula`）**：`(row, children, parent, ref, descendants)` 只读批量/增量求值；
    2. **列默认值公式（`ColumnOptions.default_formula`）**：无行上下文，建行时由 `CoreService` 按每任务注入的 `FormulaClock` 求值一次并严格按目标列类型强转校验（Web/远程客户端委托 `teabloom-server` 权威预览与落库）；
    3. **列触发公式（`ColumnOptions.trigger_formula`）**：接收只读 `(row, old, value)`，区分返回语义（`undefined` → `TriggerEvalOutcome::Keep` 保留原值，`null` → `TriggerEvalOutcome::Set(CellValue::Null)` 清空），监听 `trigger_watch_columns` 变更（或 `trigger_on_create` 建行），经 `TriggerPlan` 拓扑无环校验后在 `CoreService` 单事务内级联执行；单次写入上限 `MAX_TRIGGER_EVALS_PER_WRITE = 32`（达上限整批放弃触发结果避免半结果并写 `trigger_warning` 审计），`TriggerPlan::build` 或单列求值失败写审计并在 REST/MCP 写响应返回 `trigger_warnings`。
  - **共享纯函数辅助库**（公式列、默认值公式与触发公式共用）：
    - 聚合与数学：`sum(arr)`, `avg(arr)`, `count(arr)`, `min(arr | ...nums)`, `max(arr | ...nums)`, `round(n, digits?)`, `floor(n)`, `ceil(n)`, `abs(n)`, `clamp(v, lo, hi)`；
    - 字符串：`concat(...vals)`, `upper(s)`, `lower(s)`, `trim(s)`；
    - 日期/时间（由每任务显式注入的 `FormulaClock` 提供，任务结束自动清理，零跨任务污染）：`today()`, `now()`, `addDays(date, days)`, `dateAdd(date, amount, unit)`, `startOfWeek(date?)`, `endOfWeek(date?)`, `startOfMonth(date?)`, `endOfMonth(date?)`, `startOfYear(date?)`, `endOfYear(date?)`, `year(date?)`, `month(date?)`, `day(date?)`, `weekday(date?)`, `daysBetween(a, b)`, `formatDate(d, fmt?)`（同时保留 `add_days`/`date_add`/`start_of_week`..`end_of_year`/`days_between`/`format_date` 兼容别名）。
- **禁用能力**：沙箱内不注入网络、文件系统、定时器等副作用 API，日期/时间统一经显式 `FormulaClock` 注入，保证公式纯函数、可重复求值。

### 5.2 依赖 DAG 与自底向上求值

1. **依赖分析与防环**：
   - 保存公式列时，在 `crates/core` 对表达式做静态标识符扫描（提取 `row.<col>`、`children` / `descendants` 点访问与 `["col"]` 括号成员访问、`ref("<col>")`），结合可选显式依赖构建列依赖有向图 `FormulaGraph`。
   - 对列依赖图做拓扑排序，若存在环依赖（如 A 依赖 B 且 B 依赖 A，或 `parent.<tree_agg_col>`）直接在保存阶段拒绝并报错。
2. **求值顺序与视图无关拓扑**：
   - 公式求值统一从 `snapshot.rows` 的逻辑 `parent_id`（受 `schema.tree_enabled` 控制，按 `(sort_order, id)` 规范排序）构建树拓扑，彻底脱离 `flat_mode` / 折叠 / 临时列排序 / 筛选等 UI 视图态，确保桌面端 TreeGrid、Flat Grid 与 MCP `get_tree` / `query_rows` 结果 100% 一致；
   - 拓扑序逐列求值；
   - 若某公式列引用了 `children` 或 `descendants`（树汇总列），对该列按 **显式迭代栈后序 DFS（叶子节点 → 根节点）** 遍历整棵树，保证计算父节点时所有子孙节点的该列结果已经就绪，单趟完成整棵树汇总（`descendants` 同列求值趟内复用冻结行基对象 + `Object.create(base)` 只读包装，控制 32 MB 内存预算）。
3. **增量缓存与精确失效**：
   - 缓存键概念上对应 `(row_id, row_version, formula_version)`。
   - 单行编辑时，仅重算：
     1. 该行受变更列影响的下游公式列；
     2. 若存在树汇总公式列，沿 `parent_id` 向上仅重算该行的祖先链（`O(tree_depth)`），而非全表重算。

### 5.3 `rquickjs` 线程模型与安全沙箱（`0.15.0`）

- **执行线程模型**：在 `crates/core` 启动一个**专用的单线程 QuickJS Worker（`std::thread` + 有界 channel）**处理公式批次求值。
  - 相比开启 `rquickjs` 的 `futures` + `parallel` 在 Tokio 多线程间加锁竞争，单线程 Worker 复用同一个 `Runtime`/`Context` 和预编译字节码，批量求值几千行几乎无锁开销，且完全不阻塞 GPUI 渲染线程与 Tokio 数据库 I/O 线程。
- **硬性资源限制**（参考 [`rquickjs` 文档](https://docs.rs/rquickjs/latest/rquickjs/struct.AsyncRuntime.html)）：
  - **栈上限**：`rt.set_max_stack_size(256 * 1024)`（256 KB）。
  - **内存上限**：`rt.set_memory_limit(32 * 1024 * 1024)`（32 MB）。
    > **关键坑点**：编译 `rquickjs` 时**严禁开启 `rust-alloc` 或 `allocator` feature**——在自定义分配器模式下，QuickJS 的 `set_memory_limit` 会退化为 no-op 而不生效。
  - **防死循环超时中断**：`rquickjs` 不提供内置 timeout API，需注册 `rt.set_interrupt_handler(...)`，检查原子共享的本次求值 deadline（例如单格 50 ms / 整批 500 ms），超时返回 `true` 抛出不可捕获异常，由引擎接住并将该格标记为 `CellValue::Error(FormulaError::Timeout)`。

### 5.4 SQL 与 QuickJS 的分工边界

- 常规筛选、排序、分页、聚合接口直接基于 PostgreSQL 原生列（必要时加索引）。
- 跨行、树汇总、复杂条件逻辑统一由 `crates/core` 的 QuickJS 引擎计算，GUI 与 MCP 共用同一结果。
- 后续若有「高频按简单计算值走 PG 索引查询」的场景，可作为可选增强支持 PostgreSQL `GENERATED ALWAYS AS (...) STORED` 列，但非 V0.1–V0.2 必需项。

---

## 6. 多组件页面（`DockArea`）与插件扩展边界

### 6.1 `DockArea` 页面组织与持久化

基于 `gpui-kit` `0.12.x` 的 Dock API（[Dock 文档](https://gpui-kit.com/component/dock)）：

- 初始化工作区：`let (dock_area, dock_skin) = DockSkin::dock_area("main-dock", Some(1), window, cx);`
- 布局编排：使用 `DockLayout::h_split()` / `DockLayout::v_split()` / `DockLayout::tabs()` 组合多面板（例如左 65% `TreeGridPanel`，右 35% 上下分屏 `DetailCardPanel` + `LinkedSubTablePanel`）。
- 每个内置面板实现 `EventEmitter<PanelEvent>`、`Focusable`、`BasePanel`、`Panel`、`Render`，并通过 `register_panel(cx, panel_type, factory)` 注册反序列化工厂。
- 监听 `DockEvent::LayoutChanged`，防抖后调用 `dock_area.read(cx).dump(cx)` 将 `DockAreaState` 序列化为 JSON 写入 `teabloom_meta.pages.dock_state_json`；启动或切页时通过 `area.load(state, window, cx)` 一键还原。

### 6.2 多组件联动机制

通过 `teabloom_meta.widget_links` 声明式配置，支持两类核心联动：

- **`detail_of_selected`**：目标 `DetailCardPanel` 订阅源面板的 `SelectionChannel`，自动展示当前选中记录的全部字段、备注与父子上下文，支持直接编辑并回写同一个 `TableStore`。
- **`filter_by_foreign_key`**：目标子表订阅源面板选中行的 `RowId`，自动以 `target_column_name == selected_row_id` 过滤（例如左侧选中「仓库 A」，右侧自动列出「仓库 A」下的所有库存明细）。

### 6.3 `gpui-shell`（QuickJS）插件扩展宿主（已落地 · 1A 最小权限）

`crates/app` 已关闭 `webview` feature 接入 `gpui-shell = "1.0.0"`（`default-features = false, features = ["gpui-pre", "quickjs", "components"]`），与内置纯 Rust 高频视图共享同一 `WidgetFactory` / `DockHostRegistry` / `SelectionChannel` 边界（`crates/app/src/plugins/{mod,host_module,panel}.rs`）：

```rust
/// 所有内置视图与外部 `gpui-shell` 插件共享的注册边界
pub trait WidgetFactory: Send + Sync {
    fn kind(&self) -> &'static str;
    fn create_panel(
        &self,
        widget_id: String,
        config: serde_json::Value,
        ctx: WidgetHostContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Arc<dyn BasePanelView>;
}
```

核心架构与安全不变量（1A 最小权限策略）：
- **零执行发现与清单校验**：扫描 `~/.config/teabloom/plugins`（支持 `TEABLOOM_PLUGINS_DIR` 覆盖）中的 `gpui-shell.json` 清单，发现阶段零 JS 执行；强制拒绝任何声明了远程 `dependencies` 或 `fs`/`network`/`clipboard`/`process` 能力请求的插件，仅允许空系统能力或可选插件私有 `storage`；新发现插件默认禁用，启用态持久化于 `config.toml` 的 `enabled_plugins`。
- **只读 `teabloom` `HostModule`**：通过 `TokioBridge` + `CoreService` 异步暴露 `list_tables` / `describe_table` / `query_rows` / `get_tree` 及同步 `get_selection`，仅返回逻辑表名与数据，不暴露物理 Schema、连接凭证或写库/DDL 能力。
- **故障隔离与布局兼容**：`ShellWidgetPanel` 订阅 `SelectionChannel` / `TableState` 自动刷新，脚本语法或运行期异常时仅在插件面板内渲染双语错误卡片与「重新加载」按钮；`DockArea` 布局反序列化前通过 `prune_unknown_shell_panels` 优雅跳过已禁用或已删除的 `shell:<id>/main` 面板，避免损坏主布局。
- **官方示例插件**：仓库内提供免编译示例 `plugins/examples/row-inspector/`。

---

## 7. MCP Server 设计（`crates/mcp`）

基于官方 Rust MCP SDK **[`rmcp` `3.12.x`](https://lib.rs/crates/rmcp)**（[modelcontextprotocol/rust-sdk](https://github.com/modelcontextprotocol/rust-sdk)）构建独立二进制 `teabloom-mcp`，直接链接 `crates/core`。

### 7.1 传输模式与安全约束

- **`stdio` 模式（默认）**：供本地 Claude Code、Delta 等客户端按需拉起，零端口暴露。
- **`StreamableHttpService` 模式（可选 `--http`）**：默认仅绑定 `127.0.0.1:<port>`，强制支持通过环境变量配置 Bearer Token 校验，避免局域网未授权写库。
- 所有写操作均走 `crates/core` 同一套白名单校验、事务提交与 `LISTEN/NOTIFY` 广播——AI Agent 修改数据后，开着的 Teabloom 桌面端自动实时刷新。

### 7.2 MCP Tool 清单（22 个工具 + 官方 Skills）

`crates/mcp` 模块化为 `main.rs`（CLI）、`http.rs`（Streamable HTTP + Bearer 鉴权）、`params.rs`（参数 Schema 与校验）与 `server.rs`（22 个工具实现，默认紧凑 JSON 输出以节省 Agent Token）：

| 分类 | Tool 名称 | 关键入参 | 行为与安全保障 |
| :--- | :--- | :--- | :--- |
| **发现** | `list_tables` | — | 返回所有注册表名、显示名、行数、是否开启树视图 |
| **发现** | `describe_table` | `table` | 返回列定义（类型、枚举、外键、公式表达式）、树配置、视图列表 |
| **Schema** | `create_table` / `update_table_meta` / `drop_table` | `name` / `table`, `confirm` | 事务性建表、改显示名/树开关；删表需显式 `confirm: true` |
| **Schema** | `add_column` / `update_column` / `drop_column` | `table`, `column` | 事务性增/改/删物理列（含安全类型转换、枚举选项、单位与 Stepper 配置） |
| **视图** | `list_views` / `create_view` / `update_view` / `delete_view` | `table` / `view_id`, `config?` | 读写 `teabloom_meta.views`，禁止删除表的最后一个视图 |
| **查询** | `query_rows` | `table`, `filters?`, `sort?`, `limit?`, `offset?`, `include_formulas?`, `columns?`, `omit_nulls?`, `view_id?` | 列投影（不含公式列时自动跳过 QuickJS）、`omit_nulls`（默认 `false`）、结构化筛选（精确 `eq`/`ne`、`in`/`not_in`、`is_null`、`contains`/`starts_with`、数值与 `YYYY-MM-DD` 范围、未知列报错） |
| **查询** | `get_tree` | `table`, `root_id?`, `max_depth?`, `include_formulas?`, `columns?`, `omit_nulls?` | 拉取子树并附带自底向上树汇总公式结果，支持列投影与空值省略 |
| **写入** | `create_row` / `update_row` / `delete_row` | `table`, `id`, `values`/`patch`, `child_policy` | 严格类型校验、可选 `expected_row_version` 乐观锁、显式子节点删除策略（`reject`\|`reparent`\|`cascade`） |
| **写入** | `move_node` / `adjust_numeric` | `table`, `id`, `new_parent_id?` / `delta`, `min_value?` | 事务内递归 CTE 防环校验移动；原子增量更新防超扣 |
| **批量** | `batch_write_rows` | `table`, `ops` (`1..=200`) | 单 PostgreSQL 事务原子执行多行 `create`/`update`/`delete`/`move_node`/`adjust_numeric`，支持 `client_ref`/`parent_ref` 单次原子建树并共享 `batch_id` |
| **公式** | `upsert_formula_column` | `table`, `name`, `display_name`, `formula_expr`, `unit?` | 先做 JS 语法编译 + DAG 环检测 + 抽样行 dry-run 验证，全部通过后写入元数据 |
| **审计** | `list_row_history` | `table`, `row_id?`, `actor_source?`, `limit?`, `offset?` | 只读查询行级或表级审计日志（单行回滚仅在桌面端 UI 触发） |

官方可复用 Skills 位于仓库根目录 `skills/`（5 个 `SKILL.md`），可通过 `scripts/install-skills.sh` 软链安装至 `~/.claude/skills/` 或 `~/.agents/skills/`。

---

## 8. 分阶段实施路线与验收标准

### V0.1：可用主表 + 原生 TreeGrid 原型（解决「卡」和「没树表」）
- **交付范围**：
  - 初始化 Cargo Workspace（`core` / `app` / `mcp` 骨架）与 `teabloom_meta` SQL 迁移。
  - 实现 `crates/core` PostgreSQL CRUD、乐观锁、同级排序、`TreeIndex` 扁平化与防环校验。
  - 实现 `crates/app` 基于 `gpui-kit` `DataTable` 的虚拟滚动 TreeGrid，支持展开/折叠、同级排序、筛选保留祖先上下文，以及核心列类型（文本、数字、勾选、单选、日期）的原位编辑（含中文 IME 防误提交）。
- **验收标准**：
  - 构造 10,000 行、4 层深度的混合 Todo/仓储测试表，冷启动加载后滚动与展开/折叠无掉帧；
  - 双窗口同时编辑同一行可触发乐观锁冲突保护；外部 `psql` 校验数据与结构完全一致。

### V0.2：QuickJS 共享公式 + 多组件联动 + MCP 闭环（替代 Grist 日常使用）
- **交付范围**：
  - `crates/core` 落地单线程 QuickJS Worker、依赖 DAG、后序 DFS 树汇总、内存/超时沙箱与增量缓存。
  - `crates/app` 接入 `DockArea`、`DetailCardPanel`、`SummaryBarPanel`、`SelectionChannel` 联动与布局持久化。
  - `crates/core` 接入 PostgreSQL `LISTEN/NOTIFY` 轻量增量刷新。
  - `crates/mcp` 完成上述 10 个核心 MCP Tool（`stdio` + `StreamableHttpService`）。
- **验收标准**：
  - 在 Claude Code / Delta 中调用 `adjust_numeric` 扣减库存或更新子任务状态，桌面端树表、父节点汇总公式和右侧详情卡片在 200 ms 内自动刷新；
  - 写入死循环公式（如 `while(true){}`）在 50 ms 内安全中止并显示 `#TIMEOUT`，不卡死 UI。

### V0.3：自定义小组件与插件生态
- **交付范围**：
  - 基于内部 `WidgetFactory` / `CommandHandler` 接入 `gpui-shell`（QuickJS 插件宿主）。
  - 提供官方示例插件：看板/状态分组小组件、自定义外部数据导入插件（如独立 Grist/CSV 迁移插件）。
- **验收标准**：
  - 无需重新编译 `teabloom` 二进制，放入插件目录即可动态加载并在 `DockArea` 中与主表联动。

---

## 9. 已确认的 V0.1 边界决策

1. **PostgreSQL 连接配置**：单库直连模式，优先读取环境变量 `DATABASE_URL`，次选 `~/.config/teabloom/config.toml`（不内置多连接切换器）。
2. **联调样板表**：随初始化与 seed 脚本提供两张贴近真实需求的示例表——**树状 Todo 任务表（`todos`）** 与 **树状货位/仓储库存表（`inventory`）**，并附带万行级压测数据生成能力。
3. **跨表外键（`reference` 列）**：排入 **V0.2** 与 QuickJS `ref()` 公式及联动子表一并实现；V0.1 聚焦核心列类型（文本、数字、整数、勾选、单选、多选、日期）与原生 TreeGrid 体验。

---

## 10. 面向多工作区与规模化的架构演进边界（Architecture Guardrails）

以类似 AFFiNE 的演进形态为远期参考（本地流畅优先 + 自托管多工作区 + 可选规模化云端协作），现阶段坚持「一表一物理表」与直连 PostgreSQL 的简洁和性能红利，仅守住低成本单向门边界，不做过早设计。

### 必须长期遵守的 4 条架构护栏

1. **存储边界收口（`CoreService` 屏蔽具体存储实现 — P2-1 已落地）**：
   - 上层 `crates/app` 与 `crates/mcp` 已 100% 统一通过 `CoreService` 访问后端，`CoreService` 已移除 `pub fn store(&self) -> &PgStore` 穿透入口，`crates/app` 与 `crates/mcp` 中 `core.store()` 直调为 `0` 处；桌面端实时事件监听统一经 `CoreService::subscribe_changes()` 订阅，不再直接耦合 `spawn_change_listener(database_url)`。
   - `crates/core` 已抽象并导出 `StoreKind`（`Postgres` / `Sqlite` / `InMemory`）、`ChangeSubscriber` 与异步 `WorkspaceStore` trait（`crates/core/src/store.rs`），`CoreService` 内部基于 `Arc<dyn WorkspaceStore>` 动态分发运行。`PgStore`（强类型物理表 + 事务 + 行级审计 + `PgListener` 16ms 合批）、`SqliteStore`（`crates/core/src/sqlite_store.rs`，复用 `sqlx` 内置 `libsqlite3`，`WAL` + `synchronous = NORMAL` + `foreign_keys = ON` + `busy_timeout = 5000` + `BEGIN IMMEDIATE` 写事务 + 内部元数据/行/视图/布局/审计表，Unix `0700`/`0600` 权限，桌面端与 `teabloom-mcp` 共用同一 `.db` 文件且不启用重复的 SWR `DiskCache`）与 `InMemoryStore`（`crates/core/src/memory_store.rs`，短临界区 `RwLock` + 原子批量/导入/粘贴回滚）均完整实现该 trait，桌面端 Demo 模式统一收口于 `CoreService(Arc::new(InMemoryStore))` 背后且不写 `DiskCache`。
   - 后续无痛扩展多连接 PG 或远期 `RemoteApiStore`（服务端按规模选用每 Workspace 独立 DB / Schema 物理表，或在万级多租户 SaaS 场景替换为共享表 + `workspace_id` + RLS）时，TreeGrid、QuickJS 公式引擎、MCP 与 Skills 均无需重写。
2. **逻辑契约与物理存储解耦**：
   - UI、MCP 工具、Skills 与视图配置只引用逻辑表名 / 列名与 `TableSchema`，禁止把 `teabloom_data.*`、`teabloom_meta.*` 等物理 Schema 细节泄露到上层契约。
   - 后续在单库内支持多 Workspace 时，只需在 `teabloom_meta.tables` 中解耦逻辑 `name` 与 `physical_name`（如 `t_<id>`）即可对上层透明切换。
3. **结构化 Mutation + 审计归因作为唯一写入路径**：
   - 所有写操作统一走结构化命令（`create` / `update` / `delete` / `move_node` / `adjust_numeric` / `batch_write_rows`），携带 `row_version` 乐观锁与 `AuditContext`（`actor_source` / `actor_detail` / `batch_id`）。
   - 为未来服务端鉴权记人名（`actor_detail = user_id`）以及离线可写后的 Outbox 队列回放预留一致语义。
4. **显式 Workspace 上下文思维（P2-2a 多连接 Profile 已落地）**：
   - `config.toml` 已向后兼容支持 `active_workspace_id`、`actor_name` 与 `[[workspaces]]`（`WorkspaceProfile` 含 `WorkspaceKind::Postgres` 预留 SQLite 扩展位），旧单 `database_url` 自动映射为 `Default` Workspace；桌面端支持侧边栏切换器、`Settings → Workspaces` 与 `Cmd/Ctrl+K` 隔离切换（停止旧 `ChangeSubscriber`、递增 `connect_seq` 防串台、隔离 SHA-256 `DiskCache` 与每表 Undo 栈），`teabloom-mcp` 支持 `--workspace` / `TEABLOOM_WORKSPACE` 路由，操作人身份 `actor_name` 统一写入 `AuditContext.detail`。
5. **附件列与可选对象存储边界（`ColType::Attachment` + `ObjectStore` — P2-4 已落地）**：
   - `ColType::Attachment` 在 PostgreSQL 中直接映射为 `JSONB`（零历史表 Migration），单元格仅持久化脱敏后的 `Vec<AttachmentItem>` 元数据（`id`/`key`/`filename`/`content_type`/`size_bytes`/`sha256`/`width`/`height`/`uploaded_at`），绝不落库凭证或签名 URL。
   - 对象存储经 `ObjectStore` trait 解耦，S3 兼容客户端（`S3ObjectStore`，复用既有 `hyper` + `hyper-rustls` + `sha2` 实现纯 Rust AWS SigV4）挂在可选 Cargo feature `s3`（`default = ["s3"]`）下，`--no-default-features` 可零 S3 绑定独立编译。
   - 安全护栏统一收口在 `crates/core/src/storage.rs`：端点白名单（仅 `https://` 与环回 `http://localhost` / `127.0.0.1` / `[::1]`）、单文件 ≤ 25 MiB、单格 ≤ 20 附件、拒绝空文件、文件名防路径穿越清洗、禁止内联预览 `image/svg+xml`（仅允许 `png`/`jpeg`/`webp`/`gif`）、下载强制 SHA-256 校验、本地 `AttachmentCache` 沿用 `<cache_dir>/attachments/<sha256(endpoint|bucket)>/<sha256>`（`0700`/`0600` 原子写），以及删除单元格引用时不发 `DeleteObject` 以保障 Undo/Redo 与行级审计回滚可恢复。

### 现阶段明确不提前做的 3 件事

1. 不提前推翻「一表一物理表」改写 JSONB / EAV 宽表（通过存储 trait 边界保持该决策可逆）。
2. 不对强结构化表格引入 CRDT（Yjs / Loro）；坚持乐观锁 + 原子数值增减 + 防环事务 + 行级审计回滚。
3. 不在个人 / 单库阶段提前引入独立鉴权 API Server 或账号系统。

---

## 11. 参考资料

- [GPUI Kit — DataTable 文档](https://gpui-kit.com/docs/components/data-table.md)
- [GPUI Kit — Dock 组件文档](https://gpui-kit.com/component/dock)
- [GPUI Kit — Shell 插件运行时文档](https://gpui-kit.com/shell) / [Shell Elements 现状](https://gpui-kit.com/shell/elements) / [Capabilities 清单](https://gpui-kit.com/shell/capabilities)
- [`rquickjs` on crates.io (`0.15.0`)](https://crates.io/crates/rquickjs) / [`AsyncRuntime` 资源限制与中断 API](https://docs.rs/rquickjs/latest/rquickjs/struct.AsyncRuntime.html)
- [Official Rust MCP SDK — `rmcp` (`3.12.x`)](https://lib.rs/crates/rmcp) / [modelcontextprotocol/rust-sdk](https://github.com/modelcontextprotocol/rust-sdk)
