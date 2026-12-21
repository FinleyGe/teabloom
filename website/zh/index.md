---
layout: home

hero:
  name: Teabloom
  text: 原生树形多维表与结构化数据工作区
  tagline: 基于 Rust、GPUI、QuickJS、SQLite / PostgreSQL 与原生 AI MCP 构建 — 让人与 AI Agent 实时协作的高性能层次化数据表。
  image:
    src: /icon.png
    alt: Teabloom
  actions:
    - theme: brand
      text: 快速开始
      link: /zh/guide/getting-started
    - theme: alt
      text: AI 与 MCP 接入
      link: /zh/ai/mcp
    - theme: alt
      text: 下载发布包
      link: https://github.com/FinleyGe/teabloom/releases

features:
  - title: 原生 GPUI TreeGrid
    details: 虚拟滚动支持 10,000 行多层树表流畅展开、拖拽排序、冻结首列、中文 IME 防误触，以及 Kanban 看板与 Gantt 甘特图多视图投影。
  - title: 本地 SQLite 与 PostgreSQL 双后端
    details: 开箱即用单文件 SQLite 持久化存储，或连接 PostgreSQL 享受 LISTEN/NOTIFY 16ms 合批实时同步、多工作区切换、可选 S3 附件存储与凭证安全的本地 SWR 缓存。
  - title: QuickJS 沙箱公式引擎
    details: 使用 JavaScript 表达式访问 row、children、parent、descendants 与 ref()，具备 DAG 防环校验、自底向上树形汇总与 50ms / 32MB 沙箱隔离。
  - title: 原生 AI MCP 与官方 Skills
    details: 内置 teabloom-mcp（22 个工具，支持 stdio 与 Streamable HTTP）与 5 个官方 Agent Skills，让 Claude Code、Cursor 与 Hermes Agent 安全协同操作同一工作区。
---

## 工作区实景

<div class="tb-screenshot">
  <img src="/screenshot-main.png" alt="Teabloom 工作区 — 层级任务表与 QuickJS 公式" />
  <div class="tb-caption">层级任务工作区：支持 QuickJS 树形进度汇总公式、联动详情卡片与公式调试面板。</div>
</div>

### 多级仓储库存与原子步进器

自然建模 `仓库 → 库区 → 货架 → SKU` 等多层结构，提供行内 `−/+` 并发安全原子步进器、`single_select` 标签、跨表 `reference` 外键引用与实时库存汇总。

<div class="tb-screenshot">
  <img src="/screenshot-inventory.png" alt="多级仓储库存 TreeGrid" />
  <div class="tb-caption">4 级仓储库存树表：行内原子数量步进器与实时 QuickJS 库存价值汇总。</div>
</div>

### 10,000 行虚拟滚动 TreeGrid

基于 GPU 加速的 GPUI 原生渲染，即便在 10,000 行 4 级嵌套大表中，折叠展开、同级排序与保留祖先上下文的实时搜索依然毫秒级响应。

<div class="tb-screenshot">
  <img src="/screenshot-stress.png" alt="10,000 行虚拟滚动 TreeGrid 压测" />
  <div class="tb-caption">10,000 行 4 级树表：流畅虚拟滚动与保留祖先路径的实时检索。</div>
</div>
