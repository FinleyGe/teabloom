# Teabloom Roadmap

> **唯一迭代与任务总表**（面向研发与 AI Agent 维护）。架构与数据模型详见 [docs/design.md](design.md)，协作与验证规范详见 [AGENTS.md](../AGENTS.md)。
>
> **维护规则**：开工前先读本文件；完成条目在同一笔 commit 中勾选并更新状态；复杂多轮专题按需在 `docs/plans/<topic>.md` 沉淀实施计划，交付后将长期架构收口回 `docs/design.md`。

---

## Now / P0 — MCP & Skills（当前优先级）

目标是让 Teabloom 成为真正 AI-Agent 优先的结构化数据工作台，支撑个人 Todo、仓储及日常工作流由 Agent 高效读写。

- [ ] **MCP 工具补齐与 Token 友好化**（`crates/mcp`, `crates/core`）
  - 暴露多视图 CRUD 工具（对齐 `migrations/0003_views.sql`：`list_views` / `create_view` / `update_view` / `delete_view`）。
  - 补齐列更新（`update_column`：重命名、类型转换、选项/Stepper 更新）与表元数据更新（`update_table_meta`）。
  - 支持批量/事务性行写入（batch upsert / multi-row ops），减少高频操作往返。
  - 优化 `query_rows`：支持指定返回列（projection）与结构化条件筛选，降低 Agent 上下文 Token 消耗。
- [ ] **设置页内置 MCP 配置助手**（`crates/app`）
  - 在设置页新增 MCP 分栏，展示 `teabloom-mcp` 可执行文件路径与连通/配置说明。
  - 提供面向 Delta / Claude Code / Cursor 的一键复制配置片段（覆盖 `stdio` 与 `--http` 模式）。
- [ ] **官方 Teabloom Skills 套件**
  - 沉淀高频可复用 Skill：自然语言建表与 Schema 建模、QuickJS 公式编写与排错、CSV/Markdown/Grist 数据迁移导入、杂乱文本拆解为父子 Todo 树入库、周期性复盘与低库存预警汇总。
- [ ] **AI 与人工行级变更审计与回滚**（`migrations/`, `crates/core`, `crates/app`）
  - 在 PostgreSQL 记录行级变更历史并区分来源（桌面端手动编辑 vs MCP Agent 写入）。
  - 在右侧「详情」面板查看行级修改记录并支持一键回滚，降低放手让 Agent 改数据的心理成本。

> 实施计划：启动 P0 时按需创建 `docs/plans/mcp-and-skills.md`。

---

## P1 — 日常主力体验增强（按自用迁移痛点拉动）

个人工作流迁移上 Teabloom 后，优先按实际高频摩擦排序拉取：

- [ ] **结构化字段筛选与分组汇总（Group By）**
  - 在全文过滤之外补齐字段级条件筛选（等于/包含/范围/为空）与按单选列分组折叠 + 每组小计（计数/求和/均值）。
- [ ] **多选批量操作与剪贴板 / 导入导出**
  - `Shift` / `Cmd` 多行选择批量修改或删除；支持 TSV/Excel 直接复制粘贴进表格；支持 CSV/JSON 导入导出。
- [ ] **更多视图类型（复用 `teabloom_meta.views`）**
  - 看板视图（Kanban，按单选列泳道拖拽流转状态）与日历/时间线视图（基于日期列）。
- [ ] **全局命令面板（`Cmd/Ctrl+K`）与条件格式**
  - Zed 风格键盘流：快速切表、切视图、搜行与触发常用动作。
  - 支持按规则或 QuickJS 表达式对单元格/行条件着色（如库存低于阈值标黄、任务逾期标红、已完成置灰）。
- [ ] **树形 Rollup 公式原语与实用列类型**
  - 扩展 QuickJS 树聚合能力（如 `descendants` 递归汇总），新增 URL 链接、图片/附件缩略图与系统时间戳列（`created_at` / `updated_at`）。
  - 支持冻结首列与持久化列宽。
- [ ] **可插拔内置 Dock 小组件**
  - 基于 `DockArea` + `WidgetFactory` 扩展内置图表卡、Markdown 备注卡与库存预警卡。

---

## P2 — 多用户、工作区与公开发布准备

待个人主力打磨稳定、准备对外公开（Public Release）前推进：

- [ ] **用户管理（多用户、多 Workspace）**
  - 多用户账户与权限隔离、多逻辑 Workspace（多库或 Schema 隔离）创建与切换。
- [ ] **欢迎页与使用指引**
  - 首次启动欢迎页、开箱即用模板（Todo / 仓储 / 项目管理）以及 PostgreSQL 连接与 TreeGrid/公式交互式上手引导。
- [ ] **公开发布文档站（`website/`）与插件扩展宿主**
  - 在根目录独立创建 `website/` 承载面向外部用户的中英双语文档站（与内部 `docs/` 物理隔离）。
  - 评估并接入 `gpui-shell`（QuickJS）插件宿主，支持外部自定义小组件与集成插件。

---

## Done — 近期已交付里程碑

- [x] **工作区 UX 打磨、多视图、设置页、i18n 与 Zed 风格底栏开关**（`1247405`）
  - 自定义 macOS 图标资源、运行时 Dock 图标注册与 `scripts/bundle-macos.sh` 打包脚本。
  - 每表有界 Undo/Redo、多视图支持（`migrations/0003_views.sql`：TreeGrid / Flat Grid、列显隐与筛选排序持久化）、侧边栏表重命名与删除。
  - Deep Tea Moss 主题与统一 Lucide 线性图标、EN / `zh-CN` 双语 i18n（自动检测系统语言 + `config.toml` 持久化）、独立全窗口双栏设置页。
  - TreeGrid 交互重构：移除冗余面板标题、双击列头原地重命名（带 IME 防护）、列头锚定 Popover 添加/编辑列与 SQL 标识自动去重。
  - Zed 风格全宽底栏与左右侧边栏 / 详情 / 统计面板开关（`Cmd+B` / `Cmd+Opt+B`，右侧 `DockPlacement::Right` 布局 `v2` 自动迁移与关闭恢复）。
- [x] **Teabloom v0.1.0 最小可用闭环**（`4a8bad0` / tag `v0.1.0`）
  - 3-Crate Workspace（`crates/core`、`crates/app`、`crates/mcp`）、PostgreSQL `teabloom_meta` / `teabloom_data` 双 Schema 隔离与事务性 Schema DDL。
  - 虚拟滚动 TreeGrid、行级乐观锁与 `adjust_numeric` 原子加减、QuickJS 沙箱公式引擎与 `reference` 跨表外键。
  - `LISTEN/NOTIFY` 16ms 合批实时同步、SHA-256 凭证安全本地磁盘 SWR 缓存、Skeleton/Spinner 加载态与离线只读兜底。
  - `teabloom-mcp` 14 个工具（`stdio` + Streamable HTTP Bearer 鉴权）与 10 项真实 PostgreSQL 集成测试（含 10k 行压测）。
