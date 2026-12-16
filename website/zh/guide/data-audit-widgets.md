# 批量数据、审计与小组件

除单元格交互编辑外，Teabloom 还内置了事务级批量操作、剪贴板与文件导入导出、行级变更审计回滚以及可自由停靠的 Dock 小组件。

## 多选与批量操作

可通过勾选列、`Cmd/Ctrl + Click`、`Shift + Click`、`Shift + ↑ / ↓`、`Shift + Space` 或 `Cmd/Ctrl + A` 选中多行：

- **批量编辑字段**：在单事务中统一更新所选行的一个或多个字段（`date` 列同步支持日历 Date Picker）。
- **批量复制行（`Cmd/Ctrl + D`）**：在原位快速生成所选行副本。
- **批量树形调整**：批量缩进、反缩进或同级上下移动。
- **批量删除**：带明确的子树保护策略，防止误删子孙行。
- **一步撤销 / 重做**：所有批量写入均记录为单笔原子 Undo 条目（`Cmd/Ctrl + Z` / `Cmd/Ctrl + Shift + Z`）。

## TSV / Excel 粘贴与 CSV / JSON 导入导出

### 直接粘贴 TSV / Excel 数据

从 Excel、Google Sheets、Numbers 或 Teabloom 自身复制（`Cmd/Ctrl + C`）后，可直接粘贴进表格（`Cmd/Ctrl + V` 或右键选择 **粘贴 / 粘贴为新行**）：

- 完整兼容 Excel 引号转义、UTF-8 BOM 与尾随换行。
- 表内自复制粘贴时自动识别首行表头。
- 自动静默跳过只读公式列。
- 行数超出表尾时自动追加新行，列数超出右侧时温和提示截断。
- 单事务护栏：最高 **10 MiB**、**5,000 行**、**50,000 单元格**，支持一步原子撤销/重做。

### CSV 与 JSON 导入导出

- **导出**：支持导出当前筛选/排序视图或整张表为 RFC 4180 标准 CSV（带 UTF-8 BOM 方便 Excel 直接打开）或结构化 JSON，可一并包含公式求值结果与树层级列。
- **导入**：提供导入预览与交互式列映射，严格校验全部 8 种物理列类型，并支持在单事务中拓扑还原多达 3 层的乱序树形数据且防成环（上限 **10 MiB** / **5,000 行**）。

## 行级变更审计与一键回滚

每次新增、编辑、删除、批量导入、TSV 粘贴或 MCP 写入都会自动写入行级审计日志：

- **变更来源归因**：精准区分 `desktop`（桌面端）、`mcp`（AI Agent）、`rollback`（回滚）与 `external`（外部 SQL）写入。
- **字段级 Diff 与批次号**：完整留存 `changed_fields`、`before_data`、`after_data` 及批量操作共享的 `batch_id`。
- **桌面端一键回滚**：在 **详情卡（Detail Card）** 切换到 **历史（History）** 页签即可查看单行变更记录并一键回滚。回滚内置 Schema 漂移保护（自动忽略已删除列并按当前列类型校验）。MCP 侧仅开放只读 `list_row_history`，确保回滚权限始终掌握在桌面端用户手中。

## 内置 Dock 小组件

工作区基于可拖拽拆分的 `DockArea`（布局变更自动持久化）。除 **TreeGrid**、**详情卡** 与 **统计/公式面板** 外，还内置 3 款开箱即用的 Dock 小组件：

1. **图表卡（Chart Card）**：实时联动当前视图可见行（跳过分组头、忽略 `null` 与 `#ERR`），支持 `Count` / `Sum` / `Avg` 聚合、条形图/柱状图切换、复用 `single_select` 选项配色，以及自动归并 **Top 10 + 其他**。
2. **Markdown 备注卡（Markdown Notes Card）**：轻量 Markdown 渲染（`#`~`###`、列表、任务清单、引用、行内代码与代码块），具备 **32 KiB** 护栏、CJK IME 防护，并支持按**当前表**或**全局工作区**两种作用域保存。
3. **库存预警卡（Low-Stock Alert Card）**：自动识别库存/阈值列（如 `qty` / `min_qty`）或对比固定阈值（`≤` / `<`），扫描全表叶子行（即使被当前筛选隐藏也能发现），按缺口严重度分级（红/琥珀）排序；点击条目自动清筛选、展开祖先并定位至目标行与详情卡。

## 常用快捷键清单

| 快捷键 | 功能 |
| --- | --- |
| `Cmd/Ctrl + K` | 打开全局命令面板 |
| `Enter` / `F2` / 双击 | 进入单元格内联编辑 |
| `Esc` | 取消编辑或清空多选 |
| `Space` | 切换布尔复选框，或折叠/展开树节点 |
| `Cmd/Ctrl + N` / `Cmd/Ctrl + Shift + N` | 新增同级行 / 新增子行 |
| `Cmd/Ctrl + D` | 复制所选行 |
| `Cmd/Ctrl + Backspace` | 删除所选行 |
| `Alt + ↑ / ↓` | 同级上下移动所选行 |
| `Cmd/Ctrl + ]` / `Cmd/Ctrl + [` | 缩进 / 反缩进所选行 |
| `Cmd/Ctrl + Z` / `Cmd/Ctrl + Shift + Z` | 撤销 / 重做 |
| `Cmd/Ctrl + C` / `Cmd/Ctrl + V` | 复制 TSV / 粘贴 TSV |
| `Cmd/Ctrl + F` | 聚焦表格搜索框 |
| `Cmd/Ctrl + R` | 从 PostgreSQL 刷新当前表 |
| `Cmd/Ctrl + B` / `Cmd/Ctrl + Opt + B` | 切换左侧边栏 / 右侧 Dock 面板 |
| `Cmd/Ctrl + Q` | 退出 Teabloom |
