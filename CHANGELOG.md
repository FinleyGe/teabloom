# Changelog

All notable changes to Teabloom are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- **Column Trigger Formulas (`trigger_formula`) — Unified QuickJS Engine**:
  - Extended `ColumnOptions` backward-compatibly (`trigger_formula`, `trigger_watch_columns`, `trigger_on_create`, zero DB migration) on editable physical columns, coexisting with `default_value` / `default_formula`, with static DAG cycle rejection (`CoreError::FormulaCycle`), virtual-column reference protection, and automatic cleanup on `drop_column` or incompatible type conversion.
  - Added read-only `(row, old, value)` trigger evaluation to the single authoritative QuickJS `FormulaEngine` (reusing `HELPER_PRELUDE` date/math helpers and per-job `FormulaClock`), executing in topological order inside `CoreService` (`create_row`, `update_row`, `batch_write_rows`, `paste_rows`, `import_rows`, and `adjust_numeric`) within a single transaction and optimistic-lock `expected_row_version` check, with explicit-write precedence, safe runtime error/timeout degradation, and zero client-side double triggers on `RemoteHttpStore`.
  - Added cross-protocol `skip_triggers` bypass (`CreateRowRequest`, `UpdateRowRequest`, `BatchWriteRowsRequest`), auth/CSRF-protected `POST /api/v1/tables/{table}/formulas/preview-trigger`, MCP `add_column`/`update_column`/`describe_table` passthrough, full physical-column diff capture for single-step `Cmd/Ctrl+Z` Undo/Redo (including Kanban lane drags), and a bilingual **Trigger Formula** configuration section in New/Edit Column popovers with watch-column chips, `trigger_on_create` toggle, quick presets, and live preview.
- **Column Header Drag-to-Reorder**:
  - Enabled native column header drag-and-drop reordering in TreeGrid and Flat Grid views for all non-primary business columns, keeping the selection checkbox, `#` row-number gutter, primary tree column, and trailing `+` column fixed and protected against crossing.
  - Persisted reordered column sequences through `ViewConfig.column_order` while preserving hidden columns' relative positions, keeping column widths, inline editing, context menus, and formula cells aligned, and immediately disabling dragging when the view is locked or offline/read-only.
  - Added a **Reset column order** (`重置列顺序`) action in the toolbar **Fields** menu to restore the default schema column order.
- **View Tab Drag-to-Reorder**:
  - Added single-transaction `reorder_views(table, view_ids)` across `WorkspaceStore` / `CoreService` (PostgreSQL, SQLite, InMemory, and `RemoteHttpStore`), wire protocol (`ReorderViewsRequest`), and `teabloom-server` (`PUT /api/v1/tables/{table}/views/reorder` behind session/PAT auth and CSRF guards), enforcing strict exact-set validation, preserving locked-view reorderability, updating only changed PostgreSQL rows (`WHERE position IS DISTINCT FROM $1`) to avoid spurious `teabloom_views_notify_trg` events, and broadcasting live `ViewsChanged` sync events.
  - Added native GPUI mouse drag-to-reorder on the view tab bar (unified across desktop and Web/WASM) with a themed drag ghost, left/right vertical insertion indicator, silent no-op on original slot, `Esc` cancel, locked-view reordering without active-view jumps, automatic rollback + refetch on persistence/concurrency failure, and EN/`zh-CN` localization.
- **Column Default Value Formulas (`default_formula`) — Unified QuickJS Engine**:
  - Unified `ColumnOptions.default_formula` onto the single authoritative QuickJS `FormulaEngine` (removing the standalone Rust expression evaluator) and added standard JS date/time helpers (`today()`, `now()`, `addDays(date, days)`, `dateAdd(date, amount, unit)`, ISO-Monday `startOfWeek`/`endOfWeek`, `startOfMonth`/`endOfMonth`, `startOfYear`/`endOfYear`, `year`/`month`/`day`/`weekday`, `formatDate(d, fmt?)`, plus compatibility snake_case aliases) shared across formula columns, default-value formulas, and upcoming trigger formulas with per-job injected `FormulaClock` isolation.
  - Added auth/CSRF-protected `POST /api/v1/tables/{table}/formulas/preview-default` and optional `local_date` passthrough on row creation, batch write, import, and paste requests so Web (WASM) and remote desktop clients delegate authoritative preview and row-creation evaluation to `teabloom-server` without double evaluation.
  - Aligned New Column and Edit Column popovers (`Fixed / Formula` toggle, one-click Date presets `Today` -> `today()`, `Tomorrow` -> `addDays(today(), 1)`, `+7 Days` -> `addDays(today(), 7)`, `Start of Month` -> `startOfMonth()`, live evaluation preview, and inline validation errors) in Light/Dark themes and EN/`zh-CN`.
- **Self-Hosted Web Workspace (`teabloom-server` + GPUI WASM)**:
  - Unified `teabloom-server` binary serving pre-compressed GPUI WebAssembly static assets (`--static-dir`, `.br`/`.gz` content negotiation, immutable 1-year caching for content-hashed assets, SPA fallback), `/api/v1/*` REST API, `/api/v1/events` SSE live sync, and `/mcp` Streamable HTTP from a single process backed by SQLite or PostgreSQL.
  - Lightweight single-admin authentication with Argon2id password hashing (`teabloom-server --hash-password`), fail-closed startup on non-loopback binds, IP login rate limiting, revocable `HttpOnly` session cookies, CSRF protection, and SHA-256 Personal Access Tokens (PATs).
  - Full GPUI WASM browser adapter (`crates/app` `wasm32-unknown-unknown`) with WebGPU + automatic WebGL2 fallback, 0-byte CJK OS font fallback (`CanvasFontFallback::EmojiAndCjk`), caret-tracked Chinese IME positioning, Secure Context clipboard guards, and browser file download/upload adapters.
  - Production Web build pipeline (`scripts/build-web.sh` + `web/index.html`) with `wasm-bindgen`, `wasm-opt -Oz`, content-hashed filenames, Brotli (`-q 11`) / Gzip (`-9`) pre-compression, bundled 28 KB Latin subset font, streaming MB progress loader, and bilingual WebGPU/WebGL2 fallback page.

## [0.2.0] - 2026-12-21

### Added
- **WYSIWYG Markdown Text Columns**: Per-column `Enable Markdown` toggle for `Text` columns (metadata-only, no `ALTER TABLE`), clean single-line cell previews with expand icon, live Obsidian-style WYSIWYG editing inside `DetailCardPanel` (headings, bold/italic/code, clickable task checkboxes, multi-column support with flush-on-switch protection), and a centered Markdown Focus Modal with WYSIWYG / Raw Source toggle and `Esc` auto-save.
- **In-App Changelog**: Embedded `CHANGELOG.md` viewer accessible offline from **Settings → General**, Command Palette (`Cmd/Ctrl+K`), the `Teabloom` menu, and the sidebar version badge.
- **Duplicate View & Lock View**: One-click view duplication with localized copy naming, plus view-level configuration locking across desktop UI and MCP (`locked` in `ViewConfig`).
- **Multi-Column Sort & Custom SingleSelect Order**: Up to 8 chained sort rules with a unified toolbar Sort panel, column context menus, and custom option order sorting (with inline option reordering) for `SingleSelect` columns.
- **Structured Filters & Group By Subtotals**: Field-level `AND`/`OR` filter rules across all column types, single-level `SingleSelect` grouping, and column-aligned `Count`/`Sum`/`Avg` group header subtotals.
- **Kanban & Gantt Views**: Multi-view workspace support with drag-and-drop Kanban lanes (including context menus and lane collapse) and interactive Gantt timeline scheduling with day/week/month zoom.
- **Date Picker & Practical Column Types**: Unified calendar popover for `Date` inputs, safe `URL` link columns, read-only system timestamp columns (`created_at` / `updated_at`), and `Attachment` columns with optional S3-compatible object storage.
- **TreeGrid Productivity**: Active parent subtree highlighting, drag-and-drop row reordering with hover quick-add child button, freeze-first-column toggle, persisted column widths, Excel-style fill handle, multi-row selection & batch operations, and direct TSV/Excel paste.
- **CSV / JSON Import & Export**: RFC 4180 CSV (with UTF-8 BOM) and JSON export/import with column mapping, hierarchy restoration, and single-transaction Undo/Redo.
- **Command Palette (`Cmd/Ctrl+K`) & Conditional Styling**: Fuzzy search across actions, workspaces, tables, views, and rows; searchable select dropdowns with custom option colors and row/cell conditional style rules.
- **Local SQLite & Multi-Workspace Profiles**: Out-of-the-box single-file `SQLite` backend alongside PostgreSQL, multi-workspace profile switching with operator audit attribution, Welcome screen with bilingual starter templates, and 4-step interactive onboarding.
- **Built-in Dock Widget & Plugin Host**: Pluggable general-purpose Chart dock widget (`ChartWidgetPanel`), plus a read-only `gpui-shell` QuickJS plugin host (`Settings → Plugins`).
- **MCP & Skills Suite**: 22 `teabloom-mcp` tools (`stdio` and Streamable HTTP), row-level audit history & single-row rollback, recursive `descendants` QuickJS formula rollup primitive, and 5 portable Agent Skills.
- **Dual-Platform Releases & In-App Updater**: Automated macOS (`arm64`) and Linux (`x86_64`) release bundles with SHA-256 verification and non-intrusive in-app update checks.
- **Appearance & Localization**: Light, Dark, and System theme switching plus English and Simplified Chinese (`zh-CN`) localization.

### Changed
- Completely removed the built-in vertical `InventoryAlertPanel` (suited for plugins) and legacy hidden `MarkdownNotesPanel` (superseded by per-column WYSIWYG Markdown `Text` fields), retaining only the general-purpose `ChartWidgetPanel` while silently pruning retired panels from saved Dock layouts and ignoring legacy `__widgets_v1` JSON keys.
- Replaced the inline top view creation form with a centered modal and moved the multi-select action bar to the bottom of the workspace.
- Disabled accidental left-click column header sorting in favor of the unified Sort panel and column header context menu.
- Abstracted storage behind `WorkspaceStore` and `InMemoryStore` so Demo, SQLite, and PostgreSQL backends share one `CoreService` domain boundary.

### Fixed
- Reopened the main window on macOS Dock click and canceled realtime listeners cleanly on window close.
- Disabled PostgreSQL prepared statement caching for dynamic DDL and hardened column type `USING` casts and popover error handling.
- Improved TreeGrid sorting with subtree extrema fallback for null parents and strict `NULLS LAST` ordering.
- Fixed column deletion wiring (`drop_column`) to prune dangling filter, sort, and group-by references across views.
- Fixed Group By paste coordinate mapping and flattened scroll containers for Kanban horizontal scrolling and Command Palette keyboard auto-scroll.
- Serialized per-row optimistic cell writes to prevent rapid-toggle self-conflicts.

## [0.1.0] - 2026-12-07

### Added
- Initial 3-crate Rust workspace (`teabloom-core`, `teabloom-app`, `teabloom-mcp`) with PostgreSQL `teabloom_meta` / `teabloom_data` schema isolation and transactional DDL.
- Virtual-scrolling TreeGrid with row-level optimistic locking, atomic `adjust_numeric`, sandboxed QuickJS formula engine, and cross-table `reference` columns.
- `LISTEN/NOTIFY` 16ms coalesced realtime sync, credential-safe local disk SWR cache, skeleton loading states, and offline read-only fallback.
- Initial `teabloom-mcp` server (`stdio` + Streamable HTTP with Bearer auth) and PostgreSQL integration test suite.
