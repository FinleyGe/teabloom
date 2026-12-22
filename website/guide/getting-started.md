# Getting Started

Teabloom runs natively on **macOS (Apple Silicon arm64, macOS 13.0+)** and **Linux (x86_64)**, and pairs a GPU-accelerated desktop app (`teabloom`) with a standalone MCP server (`teabloom-mcp`).

## Download & Install

Prebuilt archives are published on [GitHub Releases](https://github.com/FinleyGe/teabloom/releases) with `SHA256SUMS.txt` verification for both **Stable** (`v*.*.*`) and rolling **Nightly** channels.

### macOS (Apple Silicon `arm64`, macOS 13.0+)

1. Download the `teabloom-*-macos-arm64.zip` archive from GitHub Releases.
2. Unzip and drag `Teabloom.app` into `/Applications`.
3. `Teabloom.app` bundles both the desktop client and `teabloom-mcp` inside the application bundle.

::: tip In-App Updates & Changelog
Teabloom checks for updates silently on startup (throttled to once every 24 hours). Open **Settings → General**, the Command Palette (`Cmd/Ctrl + K`), or click the sidebar version badge (`v0.2.0`) to browse the offline **In-App Changelog**, switch between **Stable** and **Nightly** channels, or trigger an atomic self-update on macOS.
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

## Local SQLite & PostgreSQL Backends

Teabloom supports **Local SQLite** (zero-setup single-file persistence), **PostgreSQL 15+** (multi-window `LISTEN/NOTIFY` live sync), and multiple named **Workspace Profiles** (`Settings → Workspaces`):

1. **Local SQLite (Out of the Box)**: Pick **Local SQLite** from the Welcome screen or **Settings → Database** (or set `database_url = "sqlite://~/.local/share/teabloom/default.db"`). Both `teabloom` and `teabloom-mcp` can share the same local SQLite file.
2. **PostgreSQL in App Settings**: Open **Settings → Database** (or **Settings → Workspaces**), enter your `postgres://...` URL, test the connection, and save. Teabloom stores credentials in `~/.config/teabloom/config.toml` with `0600` permissions.
3. **Configuration File / Environment Variable**:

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

## Self-Host Web Workspace (`teabloom-server` + GPUI WASM)

Teabloom can also be self-hosted as a single binary (`teabloom-server`) serving the GPU-accelerated **GPUI WebAssembly** workspace alongside `/api/v1/*`, real-time SSE (`/api/v1/events`), and `/mcp`.

### 1. Build the Web Bundle & Server

Requires `wasm32-unknown-unknown`, `wasm-bindgen`, `wasm-opt` (Binaryen), `brotli`, and `gzip`:

```bash
bash scripts/build-web.sh
cargo build --release -p teabloom-server
```

`scripts/build-web.sh` compiles `teabloom-app` to `wasm32-unknown-unknown`, optimizes with `wasm-opt -Oz`, emits content-hashed assets into `dist/web/`, and pre-compresses `.br` (Brotli) and `.gz` (Gzip) siblings alongside a 28 KB Latin subset font (CJK & Emoji render zero-byte via host OS fonts).

### 2. Configure Auth & Run

`teabloom-server` enforces **fail-closed** startup on non-loopback binds: you must supply an Argon2id password hash via `TEABLOOM_ADMIN_PASSWORD_HASH` (or `--auth-config`).

```bash
# Generate an Argon2id PHC hash from stdin
printf 'your-strong-password\n' | ./target/release/teabloom-server --hash-password

# Start serving Web UI + REST API + SSE + MCP
TEABLOOM_ADMIN_PASSWORD_HASH='$argon2id$...' \
  ./target/release/teabloom-server \
    --bind 127.0.0.1:8788 \
    --database-url "sqlite://$HOME/.local/share/teabloom/web.db" \
    --static-dir dist/web
```

### 3. HTTPS Reverse Proxy & Clipboard Requirements

::: warning HTTPS & Browser Clipboard (Secure Context)
For remote or LAN access, place `teabloom-server` behind an **HTTPS reverse proxy** (Caddy, Nginx, Traefik, etc.):
- **Clipboard API**: Browsers restrict `navigator.clipboard` to **Secure Contexts** (`https://` or `http://localhost` / `http://127.0.0.1`). Over plain `http://<lan-ip>`, Teabloom Web safely degrades clipboard writes instead of throwing, whereas `https://` unlocks full clipboard support and `Secure` session cookies.
- **SSE Streaming**: Disable proxy response buffering for `/api/v1/events` (Caddy streams SSE automatically; in Nginx set `proxy_buffering off;` and `proxy_read_timeout 1h;`).
:::

Example **Caddyfile**:

```caddyfile
teabloom.example.com {
  reverse_proxy 127.0.0.1:8788 {
    flush_interval -1
  }
}
```
