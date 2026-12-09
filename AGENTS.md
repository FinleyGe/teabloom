# AGENTS.md

Universal working contract for AI coding agents operating in the **Teabloom** repository.
Do not create tool-specific duplicates such as `CLAUDE.md`; keep agent instructions consolidated here.

## 1. Repository & Workspace Layout

Teabloom is a 3-crate Rust workspace (`edition = "2024"`, `resolver = "3"`):

- `crates/core` (`teabloom-core`): Domain models (`model.rs`), SQL identifier whitelist (`ident.rs`), PostgreSQL store & migrations (`pg.rs`), in-memory snapshot & `TreeIndex` (`tree.rs`), sandboxed QuickJS formula engine (`formula.rs`), `LISTEN/NOTIFY` realtime coalescer (`realtime.rs`), credential-safe local disk SWR cache (`cache.rs`), config (`config.rs`), seed data (`seed.rs`), and shared `CoreService` (`service.rs`).
- `crates/app` (`teabloom-app`, binary `teabloom`): Native GPUI (`gpui-kit`) desktop client — TreeGrid delegate (`delegate/`: `mod.rs`, `column_popovers.rs`), Dock panels (`panels/`: `mod.rs`, `tree_grid.rs`, `detail_card.rs`, `summary_bar.rs`), workspace & settings (`workspace/`: `mod.rs`, `dock.rs`, `cache.rs`, `views.rs`, `connection.rs`, `tables.rs`, `editing.rs`, `rows.rs`, `schema_ops.rs`, `undo_ops.rs`, `settings.rs`, `modals.rs`, `chrome.rs`), popovers/sheets (`sheets.rs`), per-table Undo/Redo (`undo.rs`), theme (`theme.rs`), EN/`zh-CN` localization (`i18n.rs`), Tokio bridge (`runtime.rs`), and macOS icon helper (`macos_icon.rs`).
- `crates/mcp` (`teabloom-mcp`, binary `teabloom-mcp`): Official Rust MCP SDK (`rmcp`) server exposing 22 Teabloom tools over `stdio` and Streamable HTTP (`--http`), modularized into `main.rs`, `http.rs`, `params.rs`, and `server.rs`.
- `migrations/`: Embedded SQLx PostgreSQL migrations (`0001_init.sql`, `0002_v02.sql`, `0003_views.sql`, `0004_row_audit.sql`).
- `skills/`: Official portable Agent Skills (`SKILL.md`) for schema modeling, formula authoring, data migration, todo-tree capture, and ops digests.
- `scripts/`: Asset, macOS `.app` bundle, and skills installer scripts (`generate-icon.swift`, `bundle-macos.sh`, `install-skills.sh`).

## 2. Architecture & Runtime Invariants

- **Single source of domain truth**: Schema validation, tree invariants (cycle detection, sibling ordering, delete policies), QuickJS formula evaluation, and PostgreSQL transactions live in `crates/core`. Never duplicate business rules in `crates/app` or `crates/mcp` — GUI and MCP must always observe identical schemas, trees, and formula outputs.
- **`CoreService` storage boundary (multi-workspace / scale readiness)**: Keep `crates/app` and `crates/mcp` calling `CoreService` rather than `core.store()` directly (`crates/mcp` already has zero `core.store()` calls; do not add new `core.store()` calls in `crates/app`). Never leak physical PostgreSQL schema names (`teabloom_data.*` / `teabloom_meta.*`) into UI, MCP, or Skills contracts, and keep all writes on structured mutations carrying `AuditContext` (see `docs/design.md` §10).
- **Non-blocking GPUI thread**: Never perform database or blocking I/O on the GPUI UI thread. Dispatch async Tokio work via `TokioBridge` (`crates/app/src/runtime.rs`) and keep `DiskCache` file I/O on blocking background threads.
- **QuickJS sandbox limits**: Keep `rquickjs` without `rust-alloc` so memory, stack, and interrupt-timeout limits remain enforced on the formula worker.
- **Clean MCP `stdio`**: `teabloom-mcp` in `stdio` mode must never write logs or diagnostics to `stdout` (write only to `stderr`).
- **Desktop UI conventions**:
  - Route all user-visible desktop strings through `crates/app/src/i18n.rs` (both English and Simplified Chinese).
  - Register every newly referenced Lucide `IconName` in `AppIconAssets` inside `crates/app/src/main.rs` so the asset unit test stays green.
  - Keep CJK IME composition guards intact when editing inline inputs.

## 3. Documentation Boundary (`docs/` vs Future `website/`)

Internal engineering docs and future public user docs are strictly separated:

- `AGENTS.md`: Universal agent contract, invariants, and verification commands.
- `docs/`: **Internal engineering and agent-maintained documentation only**:
  - `docs/roadmap.md`: Single source of truth for priorities, active iterations, backlog, and completed milestones.
  - `docs/design.md`: Long-lived system architecture, PostgreSQL schema, and subsystem design.
  - `docs/plans/<topic>.md`: Created on demand only for complex multi-step initiatives (e.g. `docs/plans/mcp-and-skills.md`). Fold durable architectural outcomes back into `docs/design.md` once shipped.
- `website/` *(reserved — do not create until public docs work starts)*: Future user-facing documentation site, physically isolated from `docs/` and the Rust workspace.

## 4. Agent-Maintained Iteration Workflow

- **No-PR direct-to-`main` flow**: GitHub Pull Requests are intentionally disabled on `FinleyGe/teabloom`. Verified changes land directly on `main`. Confirm with the user before running `git commit` or `git push` unless explicitly instructed.
- **Keep plans in sync with code**:
  - Read `docs/roadmap.md` (and any relevant file in `docs/plans/`) before starting a new iteration.
  - When completing a tracked task or modifying schema/architecture, update `docs/roadmap.md` (and `docs/design.md` when applicable) in the same commit as the code change.

## 5. Verification & Security Rules

Run these checks before declaring code changes complete or committing:

```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

When modifying `migrations/`, `crates/core/src/pg.rs`, `realtime.rs`, or `service.rs`, also run the live PostgreSQL integration suite whenever `TEABLOOM_TEST_ADMIN_URL` is provided:

```bash
TEABLOOM_TEST_ADMIN_URL="postgres://<user>:<pass>@<host>:5432/postgres" \
  cargo test -p teabloom-core --test pg_integration -- --ignored --test-threads=1
```

Security invariants:
- Never hardcode or commit real database hosts, IPs, passwords, or `TEABLOOM_MCP_TOKEN` secrets in code, tests, docs, or commit messages.
- Keep `DiskCache` credential-free (SHA-256 namespace hashing, `0700`/`0600` permissions, atomic write).
