# Getting Started

Teabloom runs natively on **macOS (Apple Silicon arm64, macOS 13.0+)** and **Linux (x86_64)**, and pairs a GPU-accelerated desktop app (`teabloom`) with a standalone MCP server (`teabloom-mcp`).

## Download & Install

Prebuilt archives are published on [GitHub Releases](https://github.com/FinleyGe/teabloom/releases) with `SHA256SUMS.txt` verification for both **Stable** (`v*.*.*`) and rolling **Nightly** channels.

### macOS (Apple Silicon `arm64`, macOS 13.0+)

1. Download the `teabloom-*-macos-arm64.zip` archive from GitHub Releases.
2. Unzip and drag `Teabloom.app` into `/Applications`.
3. `Teabloom.app` bundles both the desktop client and `teabloom-mcp` inside the application bundle.

::: tip In-App Updates on macOS
Teabloom checks for updates silently on startup (throttled to once every 24 hours). You can also switch between **Stable** and **Nightly** channels or trigger an atomic self-update under **Settings → General**, or via the menu bar **Teabloom → Check for Updates…**.
:::

### Linux (`x86_64`)

1. Download `teabloom-*-linux-x86_64.tar.gz` from GitHub Releases.
2. Extract the archive and run the included user-space installer:

```bash
tar -xzf teabloom-*-linux-x86_64.tar.gz
cd teabloom-*-linux-x86_64
./install.sh
```

The installer places `teabloom` and `teabloom-mcp` in your user binary path along with the `.desktop` launcher and application icon. On Linux, **Settings → General** checks for new releases and opens the GitHub Releases page when an update is available.

## Try Demo Mode (Zero Setup)

Launch `teabloom` without configuring PostgreSQL to start immediately in local in-memory **Demo Mode**. QuickJS formulas, Kanban/Gantt views, CSV/JSON import & export, and Dock widgets all work out of the box with four sample tables:

- **Suppliers**: Flat registry referenced by Inventory.
- **Todo Tasks**: 3-level task tree with a `progress_pct` QuickJS rollup formula.
- **Warehouse Inventory**: 4-level `Warehouse → Zone → Shelf → SKU` tree with inline `−/+` steppers, `supplier_id` references, and `total_value` / `stock_alert` formulas.
- **Stress Bench (10,000 rows)**: 4-level tree table for testing virtual scrolling and ancestor-preserving search.

## Connect to PostgreSQL

When you are ready to persist data and sync live across desktop windows and AI agents, connect Teabloom to any PostgreSQL 15+ database using one of three methods:

1. **In-App Settings (Recommended)**: Open **Database Connection** in the sidebar (or **Settings → Connection**), enter your connection URL, test the connection, and save. Teabloom stores it in `~/.config/teabloom/config.toml` with `0600` permissions.
2. **Configuration File**: Create `~/.config/teabloom/config.toml`:

```toml
database_url = "postgres://<user>:<password>@<host>:5432/teabloom"
```

3. **Environment Variable**:

```bash
export DATABASE_URL="postgres://<user>:<password>@<host>:5432/teabloom"
teabloom
```

On first connection, Teabloom automatically runs its embedded SQL migrations and, if the database is empty, seeds the sample `suppliers`, `todos`, and `inventory` tables.

::: info Offline SWR Disk Cache
Teabloom maintains a credential-free local cache (`~/.cache/teabloom` on Linux, `~/Library/Caches/teabloom` on macOS) hashed by namespace with `0700`/`0600` permissions. Cold starts hydrate instantly and fall back to read-only offline viewing if the database is temporarily unreachable.
:::

## Build from Source

Requires Rust (2024 edition) and standard system build dependencies for GPUI.

```bash
git clone https://github.com/FinleyGe/teabloom.git
cd teabloom

# Run the desktop application in dev mode
cargo run -p teabloom-app

# Build optimized release binaries (`teabloom` and `teabloom-mcp`)
cargo build --release --workspace
```

The compiled binaries are placed at `target/release/teabloom` and `target/release/teabloom-mcp`.
