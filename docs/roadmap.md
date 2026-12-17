# Teabloom Roadmap

> **唯一迭代与任务总表**（面向研发与 AI Agent 维护）。架构与数据模型详见 [docs/design.md](design.md)，协作与验证规范详见 [AGENTS.md](../AGENTS.md)。
>
> **维护规则**：开工前先读本文件；完成条目在同一笔 commit 中勾选并更新状态；复杂多轮专题按需在 `docs/plans/<topic>.md` 沉淀实施计划，交付后将长期架构收口回 `docs/design.md`。

---

## Now / P0 — MCP & Skills（已完成，详见下方 Done）

P0 全部 4 项已完成并合入主线，详见实施记录 [docs/plans/mcp-and-skills.md](plans/mcp-and-skills.md)；后续新任务按需从 P1 拉取。

---

## P1 — 日常主力体验增强（按自用迁移痛点拉动）

个人工作流迁移上 Teabloom 后，优先按实际高频摩擦排序拉取：

- [x] **多字段排序（Multi-column Sort）**（P0，`p0-multi-column-sort`）
  - 已交付：零 DB Migration 与零新增依赖，全栈打通多字段排序（上限 8 条 `MAX_SORT_SPECS = 8`）：`crates/core` 在 `ViewConfig` 向后兼容扩展 `sorts: Vec<SortSpec>`（`skip_serializing_if = "Vec::is_empty"`），提供 `effective_sorts()`（优先非空 `sorts` 去重过滤 `None`，否则回退旧 `sort`）、`set_sorts()`（归一化去重限 8 条并双写同步 `sort = sorts.first().cloned()`）与 `prune_dropped_column` 同步清理，保留 `extra` 透传；`TableSnapshot` 升级为 `sorts: Vec<SortSpec>`（保留 `set_sort` 兼容方法），按顺序 `then_with` 复用 `CellValue::cmp_for_sort`（每级严格 `NULLS LAST` 含 `#ERR` 沉底、TreeGrid 每级独立 O(N) 防环子树极值回退、已删列静默跳过、最终 `sort_order ASC -> id ASC`），统一生效于 TreeGrid、Flat Grid、Group By（组内）、Kanban（泳道内）及公式重算；`crates/mcp` 与 `CoreService::query_rows_with_options` 增量支持 `sorts`（`sorts > sort > view_id`，超 8 条或非法方向返回 `invalid_params`，`should_evaluate_formulas` 检查全部排序列含次级公式列），`create_view`/`update_view`/`list_views` 100% 向后兼容；`crates/app` 新增对齐 `FilterPanel` 风格的工具栏统一「排序」面板（覆盖 TreeGrid / Flat Grid / Kanban，替代原 Kanban 专属 `btn-kanban-sort`，Gantt 隐藏，与筛选/分组面板互斥展开且支持 `Esc`/切表切视图关闭，支持增删调序、翻转方向、防重复列、一键清空、徽标计数、视图持久化与离线只读本地多排）、列头普通点击单排（保护双击重命名）与 `Shift+Click` 追加/翻转/移除多排、列头右侧 `flex_shrink_0` 防截断 `↑`/`↓` 及 `↑1`/`↓2` 序号角标、TreeGrid 拖拽落位清空全部排序并弹 `banner_switched_to_manual_order`，完整覆盖 Dark/Light 主题与 EN/`zh-CN` 双语。
- [x] **树状视图选中子项时高亮整个父级块**（P0）
  - 已交付：新增纯区间计算模块 `crates/app/src/delegate/subtree_highlight.rs`（`compute_active_subtree_block` / `ActiveSubtreeBlock`）与 `TableSnapshot::display_revision` 缓存失效修订号（O(N) 仅在选中或树投影变更时重算，行/单元格渲染 O(1) 区间判定）；树状视图中聚焦任意子项或含可见子项的已展开顶层父行时，柔和高亮其所属「顶层根节点 + 全部可见后代」整块（左侧 `3px` 连续强调条 + 块首尾 `1px` 边界线 + 极浅茶苔底纹 + 主列垂直树引导线与父级 chevron 强调，多层嵌套温和区分直接父块）；独立无子项顶层行与已折叠父行不额外加块高亮，同块多选保持块高亮、跨块多选自动关闭，平铺视图（Flat Grid）与 Group By 分组视图自动禁用；不覆盖条件格式行/单元格背景色与拖拽 `Into` 目标态，兼容冻结首列、Hover `+` 快速添加子项与筛选上下文祖先占位行，并完成 Light/Dark 双主题虚拟屏实测与 10 项单元测试。
- [x] **日期选择器（Date Picker）**（P0，`p0-date-picker`）
  - 已交付：新增统一可复用日历组件 `crates/app/src/date_picker.rs`（复用 `chrono::NaiveDate` + `gpui-kit::component::popover::Popover`，零新增 Cargo 依赖），支持 ISO 8601 周一首列、固定 6×7（42 格）月历网格、邻月补齐低对比度点选跳转、紧凑 `256px` 视口自动防裁切、高亮「今天」/已选/键盘焦点日、顶栏 `«` / `‹` / 年月快速跳转（12 月 3×4 视图 + 年份步进）/ `›` / `»`、底栏「今天 / 清空」、键盘方向键/PageUp/PageDown/`Enter`/`Esc` 导航、Dark/Light 主题适配、EN/`zh-CN` 完整双语与 `AppIconAssets` 图标注册；统一复用接入 4 处日期输入场景（TreeGrid / Flat Grid 单元格双路径编辑含 IME 护栏与 `commit_cell_value` 公式重算/Undo-Redo、`DetailCardPanel` `Date` 字段即时保存、`BatchEditForm` 批量编辑 `Date` 列、以及 `FilterPanel` `Date` 单值与 `Between` 起止筛选且离线/只读态本地筛选仍可用）。
- [x] **树状视图交互优化：行拖拽手动排序 + Hover 快速添加子项**（P0）
  - 已交付：复用行号列（`row-num-cell`）作为 Hover 拖拽抓手（`GripVertical`）与带主列标题及 `+N` 子树角标的拖拽 Ghost；树状视图三段式落点判定（顶部 25% Before / 中间 50% Into 自动展开父行 / 底部 25% After 已展开有子项时插为首子项且缩进 `depth + 1`）与平铺视图 50%/50% 同级重排；防成环（`would_create_cycle`）与原位静默 No-op、`Esc` 取消、列排序激活落位自动清排序并 Info 提示、筛选上下文祖先占位行仅允许 `Into`、分组/只读/编辑/填充柄禁用保护，复用 `CoreService::move_node_with_rebalance` 单事务持久化、公式重算、`UndoEntry::RowMoved` 一步撤销/重做与 `DemoInMemory` 兼容；树状视图 Hover 数据行在主列右侧展示 `20×20` `+` 快速添加子项按钮（双语 Tooltip、`stop_propagation` 零冲突、防连点与切表保护、自动展开父行、按默认值建子行、选中并进入主列/首个可编辑列内联编辑且全选默认文本、筛选隐藏温和 Info 提示）。
- [x] **结构化字段筛选与分组汇总（Group By）**
  - 已交付：全 9 类列（`text`/`number`/`integer`/`boolean`/`date`/`single_select`/`multi_select`/`reference`/`formula`）字段级结构化筛选（`= / ≠ / 包含 / > / ≥ / < / ≤ / 闭区间范围 / 为真 / 为假 / 为空 / 非空`、顶层 `AND`/`OR` 切换、与全文搜索 `filter_query` 和外键过滤 AND 交集叠加、未分组 TreeGrid 保留祖先上下文、未完成/非法草稿与已删列静默跳过）；按任意 `single_select` 列 1 层分组折叠（1A 扁平归组、关闭即刻恢复树形视图与展开态；选项定义顺序→遗留值字典序→底部「未分类」；隐藏 0 行空组）与 2A 分组头行内嵌列对齐小计（非空 `Count` / `Sum` / `Avg`，忽略 `Null` 与公式 `#ERR`，无有效值显示 `—`）；`DisplayRow` 投影层隔离虚拟分组头行（免疫多选、TSV 复制、编辑、填充柄与导出）；`ViewConfig` 向后兼容扩展 `filters`/`group_by` 并通过 `extra` 保留未知顶层键，MCP `list_views`/`create_view`/`update_view` 与 `query_rows(view_id=...)` 全链路打通。
- [x] **多选批量操作与剪贴板 / 导入导出**（已完成）
  - 已交付：勾选列 + `Cmd/Ctrl+Click` / `Shift+Click` / `Shift+↑↓` / `Shift+Space` / `Cmd+A` / `Esc` 多行选择、批量字段编辑 / 批量删除（含子树保护）/ 批量复制行（`Cmd+D`）/ 批量树缩进与上下移动（单事务 `CoreService::batch_write_rows` + 一步 Undo/Redo）、TSV 复制（`Cmd+C`）、行右键菜单、`Cmd+F` / `Cmd+R` / `F2` / `Cmd+Shift+E/C` 常用快捷键、**CSV（RFC 4180 + UTF-8 BOM）/ JSON 导入导出**（视图/全表导出含公式值与树层级列、导入预览与列映射、全 8 种物理列与 1A/2A 严格校验、3 层树乱序拓扑还原与防环、10 MiB / 5,000 行护栏、单 PostgreSQL 事务原子写入 `CoreService::import_rows` + `batch_id` 审计归因 + 单事务 `Cmd+Z` 撤销/重做与 `DemoInMemory` 兼容），以及 **TSV / Excel 直接粘贴进表格**（`Cmd/Ctrl+V` 仅绑 `TeabloomGrid && !Input` + 多层编辑/弹窗/写队列守卫、`Edit → Paste` 与单元格/行右键「粘贴 / 粘贴为新行」、Excel 引号转义/BOM/尾随换行纯 Rust 解析器、表内自复制首行表头自动识别、公式列静默跳过、1A 表尾溢出自动追加与 2A 右侧超列截断提示、10 MiB / 5,000 行 / 50,000 格护栏、单 PostgreSQL 事务 `CoreService::paste_rows` + `batch_id`/`paste_tsv` 审计归因 + `UndoEntry::BatchPaste` 一步原子撤销/重做与 `DemoInMemory` 一致性）。
- [x] **更多视图类型（复用 `teabloom_meta.views`）**（看板视图 Kanban 与甘特图视图 Gantt 均已交付）
  - 已交付：**看板视图（Kanban，P1-3a）** — 扩展 `ViewType::Kanban` 与 `ViewConfig.kanban` 独立持久化命名空间（含 `ViewConfig.extra` 未知键透传防覆写与 MCP `create_view`/`update_view` 局部合并）、纯领域泳道投影（`crates/core/src/kanban.rs`：最左「未分组」泳道 + 按 `SingleSelect` 选项顺序生成泳道与自定义配色 + 孤儿值兜底 + 隐藏空泳道 + 缺失分组列优雅降级）、卡片主列/附加字段/公式与 `reference` 展示、单击联动 `DetailCardPanel`、跨泳道拖拽流转（复用乐观锁 `commit_cell_value` + 公式重算 + 一步 `Cmd/Ctrl+Z` 撤销/重做且不破坏树形 `parent_id`/`sort_order`）、泳道内 `+ 新建`（含 CJK IME 防护）、看板排序与配置工具栏、**三层右键上下文菜单与泳道折叠**（卡片右键同步选中并弹出 `PopupMenu`：打开/编辑详情不误关已开面板、移动到泳道子菜单排除当前与孤儿目标、复制标题/TSV 行/创建副本/删除卡片含子树保护与一步 Undo/Redo；泳道右键新建/折叠为 `44px` 竖条且支持 `on_drop`/展开全部/切换隐藏空泳道且切表切视图自动重置；画布空白区右键展开全部/隐藏空泳道/刷新数据；只读/离线态禁用护栏与拖拽/弹窗/快捷新建防误触发）以及完整 EN / `zh-CN` 双语。
  - 已交付：**甘特图视图（Gantt View，P1-3b）** — 零 DB Migration 扩展 `ViewType::Gantt`（`"gantt"`）、`GanttScale`（`Day`/`Week`/`Month`）与 `ViewConfig.gantt` 独立持久化命名空间（保留 `ViewConfig.extra` 与 MCP `create_view`/`update_view` 局部合并及日期/单选列校验）；纯领域投影模块 `crates/core/src/gantt.rs`（闭区间 `[start, end]` 工期计算、单日期/单侧降级里程碑、无日期父行后代只读汇总条 `min..=max`、脏数据 `start > end` 视觉归一化与警示提示、时间轴网格与拖拽按日吸附/最小 1 天钳制）；独立 `crates/app/src/panels/gantt.rs` 左右分栏严格 `32px` 行高对齐 + 纵向同步滚动 + 大表窗口化虚拟渲染、左栏树形展开/折叠与筛选祖先上下文、右栏日/周/月三档刻度 + `1.5px` 红色「今天」竖线 + 一键「回到今天」、按单选列着色 + Tooltip + 单击联动 `DetailCardPanel`、任务条拖拽平移与左右 `6px` 边缘调期（通过 `CoreService::update_row` 单事务乐观锁写入 + 公式重算 + `UndoEntry::RowFieldsEdit` 一步原子 Undo/Redo + `Esc` 取消 + 只读/离线态护栏 + `DemoInMemory` 一致）、无日期列/删列双语优雅降级以及完整 Dark/Light 与 EN/`zh-CN` 双语。
- [x] **全局命令面板（`Cmd/Ctrl+K`）与条件格式**
  - 已交付：单选/多选下拉搜索与即时创建新选项（TreeGrid + DetailCard）、选项级自定义背景/字体配色与列/整行条件样式规则（`= / ≠ / 包含 / 比较 / 为真 / 为假 / 为空`，支持背景色、字体色、加粗、删除线）、列表底部内联「新增行」与列默认值、可显隐并按视图持久化的行号列（`#`）、行/列/单元格统一右键上下文菜单，以及 **Zed 风格全局命令面板（`Cmd/Ctrl+K`）**（纯 Rust Unicode/CJK 模糊匹配与双语别名、Actions / Tables / Views / 当前表内存行四类统一检索、60ms 防抖 + `search_seq` + >2,000 行后台线程非阻塞扫描、选中被筛选隐藏行自动清筛选并展开祖先路径跳转、独立焦点隔离与 CJK IME 组合态防护、离线只读/阻塞加载态守卫，以及原生 `View` 菜单、底栏入口与 `Settings → General` 快捷键清单）。
- [x] **树形 Rollup 公式原语与实用列类型**（`P1-5a` `descendants` 递归汇总公式原语、`P1-5b` 冻结首列/持久化列宽与 `P1-5c` 实用列类型均已交付；图片/附件列按裁决移至 P2 可选 S3 依赖）
  - 已交付：`descendants` 只读递归后代公式原语（`(row, children, parent, ref, descendants)`、确定性先序 DFS + `_depth`/`_is_leaf` 只读元字段、DAG 防环与括号访问依赖分析、脏环防护与 64 层 / 10,000 后代显式 `#ERR` 护栏、同列冻结基对象复用与视图无关规范逻辑树求值，确保 TreeGrid / Flat Grid / MCP 一致性），以及 **冻结首列与持久化列宽（`P1-5b`）**（`ViewConfig` 向后兼容扩展 `freeze_first_column` 默认 `true` 与 `column_widths` `[64, 960]` clamp/过滤，零 DB Migration 并保持 `extra` 未知键透传；桌面端 `TreeGrid`/`Grid` 视图级冻结左侧勾选/行号/主列开关，覆盖工具栏 `Fields` 下拉菜单、主列右键菜单、原生 `View` 菜单与命令面板且在 Kanban 视图隐藏；订阅 `TableEvent::ColumnWidthsChanged` 1px 取整 + 0.5px 变更阈值 + 350ms 防抖持久化并同步切表/切视图/重启还原；升级 `fit_column` 双击分隔线按表头与前 500 行可见内容含树缩进自动适配并支持单列/全部重置列宽；MCP `list_views`/`create_view`/`update_view` 增量支持 `freeze_first_column`/`column_widths`/`clear_column_widths` 局部合并与校验）。
  - 已交付：**实用列类型（`P1-5c`：URL 链接 + 系统时间戳 `created_at` / `updated_at`）** — 零 DB Migration 与零新增依赖：`ColType::Url`（物理 `TEXT`、复用 `url = "2"` 严格协议白名单 `http`/`https`/`mailto`、无 scheme 域名自动补全 `https://`、拒绝危险 scheme 与控制字符、`Text` ↔ `Url` 无损互转、TreeGrid / DetailCard / Kanban 链接渲染并在 `cx.open_url` 前 `is_safe_url` 二次校验、右键打开/编辑/复制、筛选排序导入导出粘贴与 QuickJS/MCP 全链路）；`ColType::CreatedAt` / `ColType::UpdatedAt`（零迁移虚拟只读投影列，仅存 `teabloom_meta.columns` 并直接投影物理表既有 `created_at`/`updated_at`，`CellValue::Timestamp(DateTime<Utc>)`、UTC RFC 3339 序列化与桌面端 `chrono::Local` 单元格 `YYYY-MM-DD HH:mm` / Tooltip & DetailCard 含秒与时区偏移展示、PG 全写路径与 `DemoInMemory` 自动维护、严格只读保护与粘贴/导入静默跳过、结构化时间筛选与精确排序）。（注：图片/附件上传列按裁决移至 P2，作为可选 S3 依赖规划。）
- [x] **可插拔内置 Dock 小组件**
  - 已交付：基于 `DockArea` + `WidgetFactory` 扩展 3 个按需开启的内置小组件（`ChartWidgetPanel`、`MarkdownNotesPanel`、`InventoryAlertPanel`），保持 `DOCK_LAYOUT_VERSION = 2` 向后兼容与精简默认布局，底栏右侧与全局命令面板（`Cmd/Ctrl+K`）统一开关、默认以 Tab 停靠右侧 Dock 并支持拖拽分屏与关闭恢复；`CoreService` 新增 `load_page_layout` / `save_page_layout` 薄封装，零迁移复用 `teabloom_meta.pages` 保留键 `"__widgets_v1"` 400ms 防抖异步持久化（兼容 `DemoInMemory` 与离线只读态，重置布局不清空小组件配置与备注）；`crates/core/src/widgets.rs` 纯领域实现图表聚合（联动当前视图可见行、跳过虚拟分组头、忽略 `Null`/`#ERR`、`Count`/`Sum`/`Avg`、条形/柱状切换、Top 10 +「其他」与单选配色复用）、轻量 Markdown 解析（`#`~`###`、段落、无序/有序/任务清单、引用、分隔线、行内加粗/斜体/代码与代码块，32 KiB 护栏、表/工作区双作用域与 CJK IME 防护）及库存预警检测（智能识别 `qty`/`min_qty` 等列、列对比/固定阈值 `≤`/`<`、树形叶子行过滤、全表扫描含筛选隐藏提示、红/琥珀分级按缺口排序及点击自动清筛选/展开祖先跳转选中并联动 `DetailCardPanel`）；完整适配 Dark/Light 主题、`AppIconAssets` 图标注册与 EN / `zh-CN` 双语。

---

## Next

P2 第一波基座（P2-1 `WorkspaceStore` 抽象）已落地，解锁 P2 第二波待自动拉取条目：

- [x] **[P2-1b] 单机 SQLite 本地存储后端**
  - 已交付：启用 workspace 既有 `sqlx` 的 `sqlite` feature（bundled `libsqlite3`，零外部数据库依赖、零 PG Migration），新增 `StoreKind::Sqlite` 与 `SqliteStore`（`crates/core/src/sqlite_store.rs`），打开时强制启用 `WAL`、`synchronous = NORMAL`、`foreign_keys = ON`、`busy_timeout = 5000` 及 Unix `0700`/`0600` 权限，基于内部元数据表 + 结构化行表（`_tb_rows` + `values_json`）与 `BEGIN IMMEDIATE` 事务完整实现 `WorkspaceStore` + `ChangeSubscriber`（`subscribe_changes()` 返回 `Ok(None)`），保持 DDL、防环、乐观锁、原子 `adjust_numeric`、批量/导入/粘贴原子回滚、多视图、布局、行级审计与 `rollback_row_to_audit` 语义一致；扩展 `TeabloomConfig` 支持 `sqlite://<path>`（含 `~/` 展开与空/目录路径校验）及 `default_sqlite_path()`/`sqlite_url_for_path()`；桌面端激活欢迎页「本地单机文件（SQLite）」一键开箱启用、`Settings → Database` 支持 `Local SQLite / PostgreSQL` 切换与路径预检保存、区分 `is_persistent_backend()`（PG + SQLite 开启审计回滚与 Seed 工具）与 `is_postgres_connected()`（仅 PG 使用 SWR `DiskCache` 与 Live sync）、底栏展示 `SQLite · <filename>` 并完善 EN/`zh-CN` 双语；`teabloom-mcp` 同步支持 `sqlite://` 共用同一本地文件（`actor_source = mcp`），22 个 MCP 工具与 QuickJS 公式零契约改动兼容。
- [ ] **[P2-2b] 多用户认证、RBAC 与独立服务端 API（`teabloom-server`）** <!-- hold -->
  - 在 P2-2a（多 Workspace Profile 管理切换与操作人审计归因，已交付）基础上，远期推进多用户账户注册/登录、应用层细粒度 RBAC 权限隔离、独立自托管服务端 API（`teabloom-server`）与多租户存储扩展。
- [x] **[P2-4] 图片/附件列与对象存储（可选 S3 依赖）**
  - 已交付：零 DB Migration 与零新增重量级依赖落地端到端图片/附件列与可选 S3 兼容对象存储闭环。`crates/core` 新增 `ColType::Attachment`（`"attachment"`，PostgreSQL 物理列类型 `JSONB`）与 `CellValue::Attachments(Vec<AttachmentItem>)`（含 `id`/`key`/`filename`/`content_type`/`size_bytes`/`sha256`/`width`/`height`/`uploaded_at`，同步支持 `PgStore` 与 `InMemoryStore`、审计回滚、`IsEmpty`/`IsNotEmpty`/`Contains` 筛选、数量+首文件名排序、QuickJS 只读元数据数组、CSV/TSV 文件名导出与仅允许转 `Text` 的列类型转换护栏）；新增 `crates/core/src/storage.rs`（`ObjectStore` trait、`InMemoryObjectStore`、可选 Cargo feature `s3` 默认开启且 `--no-default-features` 可独立编译、复用既有 `hyper`/`hyper-rustls`/`sha2`/`url`/`chrono` 实现纯 Rust AWS SigV4 `S3ObjectStore` 支持 `HeadBucket`/`PutObject`/`GetObject`/`DeleteObject`、`AttachmentCache` 凭证安全本地缓存 `0700`/`0600` + SHA-256 校验、`https://` 与环回 `http://` 端点白名单、25 MiB / 20 附件 / 禁止空文件 / 文件名防穿越 / 禁止内联渲染 `image/svg+xml` 护栏）；`TeabloomConfig` 向后兼容扩展可选 `[storage]`（`0600` 原子写）与 `TEABLOOM_S3_*` 环境变量覆盖；`crates/mcp` 保持 22 工具向后兼容；`crates/app` 新增 `Settings → 对象存储（S3）` 配置页（密文遮罩、异步 `HeadBucket` 测试连接、保存/清除、环境变量接管提示、MCP 片段零密钥泄露）、TreeGrid / Flat Grid 紧凑微缩略图/图标 + `+N` 角标、`DetailCardPanel` 多选异步上传（含 Undo/Redo）、应用内大图预览弹窗（`Esc` 关闭）、安全另存下载（SHA-256 校验）与移除引用（不发 `DeleteObject` 保障撤销与审计回滚），完整覆盖 EN / `zh-CN` 双语与 `AppIconAssets` 注册。
- [x] **[P2-5b] gpui-shell（QuickJS）插件扩展宿主**
  - 已交付：在完成 `gpui-kit 1.0.0` 升级前置基础上，在 `crates/app` 关闭 `webview` feature 接入 `gpui-shell = "1.0.0"`（`default-features = false, features = ["gpui-pre", "quickjs", "components"]`，零 DB Migration、`crates/core` 与 `crates/mcp` 零侵入）。在 `crates/core/src/config.rs` 向后兼容扩展 `enabled_plugins: Vec<String>` 与 `default_plugins_dir()`（默认 `~/.config/teabloom/plugins`，支持 `TEABLOOM_PLUGINS_DIR` 覆盖）；新增 `crates/app/src/plugins/{mod,host_module,panel}.rs` 实现零执行 `gpui-shell.json` 清单发现与 **1A 最小权限沙箱策略校验**（拒绝远程 `dependencies` 及全部 `fs`/`network`/`clipboard`/`process` 系统能力，仅允许空权限或可选插件私有 `storage`，默认禁用需手动开启）、只读 `teabloom` `HostModule`（统一走 `CoreService` 与 `TokioBridge` 暴露 `get_selection`/`list_tables`/`describe_table`/`query_rows`/`get_tree`，不暴露物理 Schema、凭证或任何写/DDL 操作）、`ShellWidgetFactory` / `ShellWidgetPanel` 接入 `DockArea` 与 `SelectionChannel` 实时联动、故障隔离双语错误卡片与重载按钮，以及 `prune_unknown_shell_panels` 布局反序列化缺失插件优雅跳过；新增 `Settings → Plugins`（EN/`zh-CN` 双语 + Dark/Light 主题）与底栏快捷开关，附带官方免编译示例插件 `plugins/examples/row-inspector/`。

---

## P2 — 多用户、工作区与公开发布准备

待个人主力打磨稳定、准备对外公开（Public Release）前推进：

- [x] **存储边界收口与后端抽象（多工作区 / 规模化前置）**（P2-1，`p2-1-workspace-store`）
  - 已交付：在 `crates/core` 新增 `StoreKind`、`ChangeSubscriber` 与异步 `WorkspaceStore` trait（`crates/core/src/store.rs`）及完整内存实现 `InMemoryStore`（`crates/core/src/memory_store.rs`，短临界区 `RwLock` + 批量/导入/粘贴 all-or-nothing 原子回滚 + 审计回滚）；`CoreService` 切换为 `Arc<dyn WorkspaceStore>` 并彻底移除 `pub fn store(&self) -> &PgStore` 穿透入口，补齐高频热路径薄封装与 `subscribe_changes()`；`crates/app` 清零全部 14 处 `core.store()` 直调与 `spawn_change_listener` 直接耦合，并将 `DemoInMemory` 统一收口至 `CoreService(Arc::new(InMemoryStore))`（保留 Demo 状态标识且不写 `DiskCache`）；新增零外部依赖 `CoreService` + `InMemoryStore` 契约测试套件，零新增 Cargo 依赖、零 DB Migration，22 个 MCP 工具契约 100% 兼容（详见 [docs/design.md](design.md) §10）。
- [x] **多 Workspace 管理切换与操作人审计归因**（P2-2a，`p2-2a-multi-workspace`）
  - 已交付：零 DB Migration 与零新增依赖，在 `crates/core/src/config.rs` 向后兼容扩展 `active_workspace_id`、`actor_name` 与 `[[workspaces]]`（`WorkspaceProfile` + `WorkspaceKind::Postgres` 预留 P2-1b SQLite 扩展位，旧单 `database_url` 无损自动映射为 `Default` Workspace，`0600` 原子持久化、重名/空 URL 校验与密码脱敏 `redact_database_url` / `display_database_target` / `sanitize_database_error`）；`AuditContext::desktop_with_actor` / `mcp_with_actor` 贯穿 `PgStore`、`InMemoryStore` 与 `DetailCardPanel` 历史页签；桌面端新增侧边栏顶部 Workspace 切换器（含 `DATABASE_URL` 环境变量覆盖徽标）、`Settings → Workspaces` 管理页（含操作人身份配置、测试连接与「仅移本地配置、不删远程库」二次确认）及 `Cmd/Ctrl+K` 快速切换，切换时安全释放旧 `ChangeSubscriber`、递增 `connect_seq`/`table_load_seq` 防串台并隔离 SHA-256 `DiskCache` 与 Undo 栈；`teabloom-mcp` 增量支持 `--workspace <id|name>` 与 `TEABLOOM_WORKSPACE`（未知 Workspace 仅向 `stderr` 输出脱敏错误并非零退出，22 个工具契约 100% 不变）。
- [ ] **多用户认证、RBAC 与独立服务端 API**（P2-2b）
  - 远期独立自托管服务端 API（`teabloom-server`）、多用户账户认证、应用层细粒度 RBAC 权限隔离与多租户存储扩展。
- [x] **欢迎页与使用指引**（P2-3，`p2-3-welcome-templates-onboarding`）
  - 已交付：零 DB Migration 与零新增依赖，在 `crates/core/src/config.rs` 向后兼容扩展 `welcome_dismissed` / `onboarding_completed` 及独立原子持久化方法；新增 `crates/core/src/templates.rs` 内置 3 套中英双语开箱模板（`Todo` 任务树、`Inventory` 仓储物料库存、`ProjectManagement` 项目排期含 Kanban/Gantt 视图，统一 ASCII `snake_case` 物理列名、QuickJS 汇总公式零 `#ERR` 与 `resolve_unique_table_name` 重名后缀去重）；新增 `crates/app/src/workspace/welcome.rs` 实现无配置冷启动居中欢迎页（含连接 PostgreSQL / 本地单机 SQLite「即将推出」预留槽 / 体验演示模式 3 列入口 + 开箱模板库双模式一键建表与离线只读保护，老用户零打扰）以及右下角 4 步非阻塞交互式上手引导，完整接入原生菜单、`Cmd/Ctrl+K` 命令面板、`Settings → General` 与侧边栏入口并适配 Dark/Light 双主题与 EN/`zh-CN` 双语。
- [ ] **图片/附件列与对象存储（可选 S3 依赖）**
  - 按需接入 S3 兼容对象存储（作为 optional dependency，避免核心单机/PG 链路强绑定），支持图片/附件上传、缩略图预览与安全下载。
- [x] **公开发布文档站（`website/`）**（P2-5a）
  - 已交付：在仓库根目录独立新建中英双语（EN `/` + `zh-CN` `/zh/`）VitePress 静态文档站 `website/`（与内部 `docs/` 与 Rust workspace 严格物理隔离），配置 Deep Tea Moss 品牌配色、Light/Dark 双主题与内置本地搜索（`provider: 'local'`），完整覆盖 Landing、快速开始、TreeGrid 与多视图、QuickJS 公式、批量操作/审计/小组件、22 个 MCP 工具与 3 客户端配置片段及 5 个官方 Skills，并补齐仅监听 `website/**` 与 `.github/workflows/docs.yml` 的 GitHub Pages 自动部署工作流。
- [x] **插件扩展宿主（`gpui-shell`）**（P2-5b）
  - 已交付：关闭 `webview` feature 接入 `gpui-shell 1.0.0` 插件宿主与 **1A 最小权限只读沙箱**、`Settings → Plugins` 管理页、故障隔离降级卡片及官方示例插件 `plugins/examples/row-inspector/`（详见上方 `## Next` 与 [docs/design.md](design.md) §6.3）。

---

## Done — 近期已交付里程碑

- [x] **双平台自动发布流水线（macOS arm64 + Linux x86_64）与应用内更新闭环**
  - **GitHub Actions 双平台发布**：统一为 `.github/workflows/release.yml`（替代原 `release-macos.yml`），共享 `prepare` 版本解析与 `v*.*.*` / `Cargo.toml` 一致性硬门禁，并行执行 `macos-26`（Apple Silicon arm64，统一 `MACOSX_DEPLOYMENT_TARGET` / `LSMinimumSystemVersion` / `min_macos = 13.0`，复用 `scripts/bundle-macos.sh` + ad-hoc 签名）与 `ubuntu-22.04`（Linux x86_64，复用 `scripts/bundle-linux.sh` 打包单顶层目录 `.tar.gz` 含 `teabloom`、`teabloom-mcp`、图标、`.desktop` 与幂等用户态 `install.sh`），双平台均通过 `teabloom-mcp --version` 门禁后由汇总 `publish` Job 原子发布双平台归档、合并版 `SHA256SUMS.txt` 与统一 `release-manifest.json`（滚动 Nightly `cancel-in-progress: true` 并清理双平台旧产物，Stable Tag `false`）。
  - **应用内更新与安全替换**：`crates/core/src/updater.rs` 实现零新增重量级依赖（复用 workspace 既有 `hyper`/`hyper-rustls`/`sha2`/`semver`/`url`）的异步清单解析（`schema_version: 1` 向后兼容支持 `assets.macos_arm64` `.zip` 与 `assets.linux_x86_64` `.tar.gz` 按平台安全后缀校验）、每跳重定向 HTTPS 白名单校验（`github.com` / `objects.githubusercontent.com` / `release-assets.githubusercontent.com`）、流式下载进度与取消、SHA-256 强校验、`.app` 完整性核验、运行态权限/只读卷/AppTranslocation 预检及 POSIX `sh` 原子备份/替换/失败自动回滚。
  - **桌面端非打断体验与双语**：支持启动后约 5 秒延迟静默检查（24 小时节流、失败静默，配置持久化至 `config.toml`）、`Settings → General` 更新卡片与频道切换（按当前平台显示包体积，Linux 保持更新提醒与 GitHub Releases 下载入口且不暴露 macOS 原地替换按钮）、底栏温和提示徽标、原生 `Teabloom → 检查更新…` 菜单及完整 EN / `zh-CN` 双语文案。
- [x] **P0 — MCP & Skills 全栈闭环（行级审计回滚、22 工具 MCP、设置助手、官方 Skills）**（详见 [docs/plans/mcp-and-skills.md](plans/mcp-and-skills.md)）
  - **行级变更审计与回滚**：新增 `migrations/0004_row_audit.sql`（`teabloom_meta.row_audit_log` + 通用触发器 + 事务局部 `set_config` 归因区分 `desktop` / `mcp` / `rollback` / `external`）；`crates/core` 实现 Schema 漂移安全的单行回滚（`rollback_row_to_audit`）；`DetailCardPanel` 新增「字段 / 历史」双页签与一键回滚（仅桌面端开放回滚，MCP 侧仅只读 `list_row_history`）。
  - **MCP 工具补齐与 Token 友好化**：`crates/mcp` 模块化为 `main.rs` / `http.rs` / `params.rs` / `server.rs`，工具由 14 个扩展至 22 个（新增 `update_table_meta`、`update_column`、`list_views` / `create_view` / `update_view` / `delete_view`、`batch_write_rows` 单事务 1..=200 操作含 `client_ref` / `parent_ref` 建树、`list_row_history`）；`query_rows` / `get_tree` 支持 `columns` 投影（自动跳过无关 QuickJS 求值）、`omit_nulls`（默认 `false`）、`view_id` 复用、紧凑 JSON 与增强结构化筛选（精确 `eq`/`ne`、`in`/`not_in`、`is_null`、`contains`/`starts_with`、数值与 `YYYY-MM-DD` 日期范围、未知列报错）。
  - **设置页 MCP 配置助手与 macOS 打包**：`SettingsSection::Mcp` 自动探测 `teabloom-mcp` 路径并后台检测 `--version`，一键复制 Delta / Claude Code / Cursor 的 `stdio` 与 `--http` 配置片段（绝不写入明文密码/Token）；`scripts/bundle-macos.sh` 同步打入 `teabloom-mcp`。
  - **官方 Teabloom Skills 套件**：新增 `skills/` 下 5 个便携 Skill（`teabloom-schema-modeling`、`teabloom-formula-authoring`、`teabloom-data-migration`、`teabloom-todo-tree-capture`、`teabloom-ops-digest`）与 `scripts/install-skills.sh` 一键安装脚本。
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
