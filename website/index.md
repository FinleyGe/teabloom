---
layout: home

hero:
  name: Teabloom
  text: Native TreeGrid & Structured Data Workspace
  tagline: Built with Rust, GPUI, QuickJS, SQLite / PostgreSQL, and first-class AI MCP — fast hierarchical tables that humans and AI agents share in real time.
  image:
    src: /icon.png
    alt: Teabloom
  actions:
    - theme: brand
      text: Get Started
      link: /guide/getting-started
    - theme: alt
      text: AI & MCP Guide
      link: /ai/mcp
    - theme: alt
      text: Download Releases
      link: https://github.com/FinleyGe/teabloom/releases

features:
  - title: Native GPUI TreeGrid
    details: Virtual-scrolled multi-level hierarchies with smooth 10,000-row performance, drag-and-drop reordering, frozen primary columns, CJK IME safety, and multi-view Kanban & Gantt projections.
  - title: Local SQLite & PostgreSQL
    details: Start with a zero-setup single-file SQLite workspace or connect to PostgreSQL with LISTEN/NOTIFY 16 ms live sync, multi-workspace profiles, optional S3 attachments, and a credential-safe local SWR cache.
  - title: Sandboxed QuickJS Formulas
    details: Write JavaScript expressions over row, children, parent, descendants, and ref() with DAG cycle detection, bottom-up tree rollups, and strict 50 ms / 32 MB sandbox limits.
  - title: First-Class AI MCP & Skills
    details: Ships with teabloom-mcp (22 tools over stdio and Streamable HTTP) and 5 portable Agent Skills so Claude Code, Cursor, and Hermes Agent collaborate safely on the same workspace.
---

## Workspace in Action

<div class="tb-screenshot">
  <img src="/screenshot-main.png" alt="Teabloom Workspace — Hierarchical Todo Tasks and QuickJS Formulas" />
  <div class="tb-caption">Hierarchical Todo workspace with live QuickJS tree-rollup formulas, linked Detail Card, and Formula Studio.</div>
</div>

### Multi-Level Warehouse Inventory & Atomic Steppers

Model deep hierarchies like `Warehouse → Zone → Shelf → SKU` with inline `−/+` concurrency-safe numeric steppers, `single_select` badges, cross-table `reference` columns, and automatic stock rollups.

<div class="tb-screenshot">
  <img src="/screenshot-inventory.png" alt="Multi-Level Warehouse Inventory TreeGrid" />
  <div class="tb-caption">4-level inventory hierarchy with atomic quantity steppers and live QuickJS rollups.</div>
</div>

### 10,000-Row Virtual-Scrolled TreeGrid

Native GPU-accelerated GPUI rendering keeps folding, sorting, and ancestor-preserving search instantaneous even across 10,000-row nested tables.

<div class="tb-screenshot">
  <img src="/screenshot-stress.png" alt="10,000-Row Virtual-Scrolled TreeGrid" />
  <div class="tb-caption">10,000-row, 4-level tree table with instant collapse/expand and real-time filtering.</div>
</div>
