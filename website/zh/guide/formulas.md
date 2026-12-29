# QuickJS 公式引擎

Teabloom 内嵌 **沙箱化 QuickJS（`rquickjs`）** JavaScript 公式引擎，桌面端（`teabloom`）与 MCP 服务端（`teabloom-mcp`）共用同一套实现，确保人机看到的公式结果完全一致。无公式列的表会自动零开销短路。

## 执行上下文

公式既可以是单个 JavaScript 表达式，也可以是带 `return` 的多语句代码块。每次求值都会注入以下 5 个参数：

| 参数 | 说明 |
| --- | --- |
| `row` | 当前行的物理列与上游公式列键值对象（如 `row.price`、`row.status`）。 |
| `children` | 直接子行对象数组，按**自底向上**顺序预先求值，父行可直接汇总子行公式结果。 |
| `parent` | 直接父行对象，顶层行为 `null`（为保证无环，自动排除依赖 `children` 或 `descendants` 的聚合列）。 |
| `ref(colName)` | 解析当前行的 `reference` 外键列，返回目标行对象；未设置或悬空时返回 `null`（如 `ref("supplier_id")?.lead_days`）。 |
| `descendants` | 当前行全部后代节点的只读前序 DFS 数组（不含 `row` 自身；叶子行或平铺表为 `[]`），按 `(sort_order, id)` 确定性排序。 |

`descendants` 中的每个元素附带两项只读树元信息：

- `d._depth`：相对当前 `row` 的深度（直接子项为 `1`，孙级为 `2`，以此类推）。
- `d._is_leaf`：该后代节点没有子项时为 `true`。

## 内置辅助函数

统一的 QuickJS 公式运行时（虚拟公式列、列默认值公式 `default_formula` 与列触发公式 `trigger_formula` 共用）预置了以下纯函数：

- **聚合与数学**：`sum(arr)`、`avg(arr)`、`count(arr)`、`min(arr | ...nums)`、`max(arr | ...nums)`、`round(n, digits?)`、`floor(n)`、`ceil(n)`、`abs(n)`、`clamp(v, lo, hi)`。
- **字符串**：`concat(...vals)`、`upper(s)`、`lower(s)`、`trim(s)`。
- **日期与时间**（由每任务显式注入的 `FormulaClock` 提供）：`today()`、`now()`、`addDays(date, days)`、`dateAdd(date, amount, unit)`、`startOfWeek(date?)`、`endOfWeek(date?)`、`startOfMonth(date?)`、`endOfMonth(date?)`、`startOfYear(date?)`、`endOfYear(date?)`、`year(date?)`、`month(date?)`、`day(date?)`、`weekday(date?)`、`daysBetween(a, b)`、`formatDate(d, fmt?)`。

## 默认值公式与列触发公式

除只读虚拟公式列外，可编辑物理列同样直接复用同一套 QuickJS 引擎：

- **列默认值公式（`default_formula`）**：新建行时无行上下文求值一次（如 `today()`、`addDays(today(), 7)`、`'任务-' + formatDate(today(), 'YYYYMMDD')`），与静态 `default_value` 互斥。
- **列触发公式（`trigger_formula`）**：当监听的物理列（`trigger_watch_columns`）发生变化（或开启 `trigger_on_create` 建行）时按拓扑序执行，接收只读 `(row, old, value)`。例如状态改为完成时自动记录完成日期且保留已有值：`row.status === "Done" ? (value ?? today()) : value`。

## 沙箱限额与 DAG 防环

所有公式在隔离工作线程中运行，无任何文件系统、网络或进程全局对象：

| 护栏项 | 限额 |
| --- | --- |
| 单单元格超时 | **50 ms** |
| 批量求值超时 | **2,000 ms** |
| JS 调用栈上限 | **256 KB** |
| JS 堆内存上限 | **32 MB** |
| `descendants` 最大相对深度 | **64 层** |
| `descendants` 单行最大后代数 | **10,000 行** |

- **DAG 循环依赖校验**：通过公式面板或 MCP `upsert_formula_column` 保存公式前，引擎会解析依赖图并拒绝循环引用（返回 `#CYCLE`）。
- **优雅错误标记**：运行时异常标记为 `#ERR`，超时标记为 `#TIMEOUT`，引用失效标记为 `#REF`，不会阻塞或崩溃界面。
- **超大规模子树建议**：若单个父节点后代超过 10,000 行或深度超过 64 层，`descendants` 会返回 `#ERR` 并提示改用逐层 `children` 汇总以获得 `O(N)` 增量性能。

## 常用公式示例

### 自底向上任务进度汇总

```js
if (children.length === 0) {
  return row.done ? 100 : 0;
}
return round(avg(children.map(c => c.progress_pct)), 0);
```

### 仅汇总叶子节点的子树库存价值（`descendants`）

```js
const leaves = descendants.filter(d => d._is_leaf);
if (leaves.length === 0) {
  return round((row.qty ?? 0) * (row.unit_price ?? 0), 2);
}
return round(sum(leaves.map(d => (d.qty ?? 0) * (d.unit_price ?? 0))), 2);
```

### 使用 `ref()` 跨表读取关联字段

```js
const supplier = ref("supplier_id");
return supplier ? `${supplier.name} (${supplier.lead_days}天)` : "—";
```

### 计算距离截止日的天数

```js
if (!row.due_date || row.status === "Done") return null;
return daysBetween(today(), row.due_date);
```
