# Row Inspector — Official Teabloom `gpui-shell` Example Plugin

A zero-build QuickJS widget plugin demonstrating Teabloom's `gpui-shell` plugin host and read-only `teabloom` host module (Security Policy **1A**).

## Quick Start

1. Copy this folder into your local Teabloom plugins directory:
   ```bash
   mkdir -p ~/.config/teabloom/plugins
   cp -r plugins/examples/row-inspector ~/.config/teabloom/plugins/row-inspector
   ```
   *(Or launch Teabloom directly with `TEABLOOM_PLUGINS_DIR="$(pwd)/plugins/examples"` for development.)*

2. Open Teabloom → **Settings → Plugins** (`Cmd/Ctrl + ,`).
3. Click **Rescan**, enable **Row Inspector**, then click **Open Panel** (or use the puzzle icon on the bottom status bar).
4. Click any row or switch tables in the main grid — the plugin panel refreshes automatically via `SelectionChannel`.

## Permissions

- System capabilities (`gpui-shell.json`): `{}` (none — no filesystem, subprocess, network, or clipboard access).
- Host API: read-only `teabloom` module (`get_selection`, `list_tables`, `describe_table`, `query_rows`, `get_tree`).
