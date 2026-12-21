pub mod host_module;
pub mod panel;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui_kit::component::dock::{DockAreaState, DockState, PanelInfo, PanelState};
use gpui_kit::{App, Entity, Window};
use gpui_shell::plugin::{MANIFEST_FILE, PluginManager, PluginManifest};
use gpui_shell::{Capabilities, ExecuteGrant, ScriptView, ShellRuntime};

use crate::widgets::WidgetHostContext;

pub use host_module::build_teabloom_host_module;
pub use panel::{ShellWidgetFactory, ShellWidgetPanel};

/// Namespace prefix shared by all `gpui-shell` plugin dock panels (`shell:<plugin_id>/<panel>`).
pub const PLUGIN_PANEL_PREFIX: &str = "shell:";

/// Default panel identifier within each Teabloom plugin.
pub const PLUGIN_DEFAULT_PANEL_ID: &str = "main";

/// Interned Dock panel name for a plugin (`shell:<plugin_id>/main`).
pub fn plugin_panel_name(plugin_id: &str) -> &'static str {
    gpui_shell::dock::panel_name(plugin_id, PLUGIN_DEFAULT_PANEL_ID)
}

/// Summary of capabilities approved under Teabloom's 1A least-privilege sandbox policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PluginCapabilitySummary {
    /// Whether the plugin requested isolated per-plugin `localStorage` persistence.
    pub storage: bool,
}

/// Discovery & validation outcome for one local plugin directory (zero JS execution).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginDiscoveryStatus {
    /// Manifest is valid and complies with Teabloom's 1A least-privilege sandbox policy.
    Ready { capabilities: PluginCapabilitySummary },
    /// Manifest parsed, but requested forbidden system capabilities or remote Git dependencies.
    PolicyBlocked { violations: Vec<String> },
    /// Manifest failed parsing, missing required fields, invalid ID, duplicate ID, or incompatible `shell-version`.
    InvalidManifest { error: String },
}

/// Inert metadata for one discovered plugin directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPlugin {
    pub id: String,
    pub name: String,
    pub version: String,
    pub shell_version: String,
    pub entry: String,
    pub root: PathBuf,
    pub status: PluginDiscoveryStatus,
    pub panel_name: Option<&'static str>,
}

impl DiscoveredPlugin {
    pub fn is_ready(&self) -> bool {
        matches!(self.status, PluginDiscoveryStatus::Ready { .. })
    }

    pub fn requests_storage(&self) -> bool {
        matches!(
            self.status,
            PluginDiscoveryStatus::Ready {
                capabilities: PluginCapabilitySummary { storage: true }
            }
        )
    }
}

/// Validate a parsed `PluginManifest` against Teabloom's **1A** least-privilege policy:
/// - Rejects any remote `dependencies` (prevents supply-chain auto-fetch).
/// - Rejects any `fs` (read/write/execute), `network` (hosts/http), `clipboard` (read/write),
///   or `process` (exit/env) capability declarations.
/// - Permits only empty capabilities (`Capabilities::default()`) or optional private `storage`.
pub fn validate_plugin_manifest_1a(
    manifest: &PluginManifest,
    root: &Path,
) -> Result<PluginCapabilitySummary, Vec<String>> {
    let mut violations = Vec::new();

    if !manifest.dependencies().is_empty() {
        violations.push("dependencies (remote Git packages are disabled)".to_string());
    }

    // 1. Inspect raw JSON `capabilities` object so even private-field grants (network/env) are caught.
    let mut requested_storage = false;
    let manifest_path = root.join(MANIFEST_FILE);
    if let Ok(raw) = std::fs::read_to_string(&manifest_path)
        && let Ok(json) = serde_json::from_str::<serde_json::Value>(&raw)
        && let Some(caps) = json.get("capabilities").and_then(serde_json::Value::as_object)
    {
        if let Some(fs_val) = caps.get("fs").and_then(serde_json::Value::as_object) {
            if fs_val
                .get("read")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|a| !a.is_empty())
            {
                violations.push("fs.read".to_string());
            }
            if fs_val
                .get("write")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|a| !a.is_empty())
            {
                violations.push("fs.write".to_string());
            }
            if let Some(exec) = fs_val.get("execute") {
                let requested = match exec {
                    serde_json::Value::Bool(b) => *b,
                    serde_json::Value::String(s) => !s.trim().is_empty(),
                    serde_json::Value::Array(a) => !a.is_empty(),
                    serde_json::Value::Null => false,
                    _ => true,
                };
                if requested {
                    violations.push("fs.execute".to_string());
                }
            }
        }

        if let Some(net_val) = caps.get("network").and_then(serde_json::Value::as_object) {
            if net_val
                .get("hosts")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|a| !a.is_empty())
            {
                violations.push("network.hosts".to_string());
            }
            if net_val
                .get("http")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|a| !a.is_empty())
            {
                violations.push("network.http".to_string());
            }
        }

        if let Some(clip_val) = caps.get("clipboard").and_then(serde_json::Value::as_object) {
            if clip_val.get("read").and_then(serde_json::Value::as_bool) == Some(true) {
                violations.push("clipboard.read".to_string());
            }
            if clip_val.get("write").and_then(serde_json::Value::as_bool) == Some(true) {
                violations.push("clipboard.write".to_string());
            }
        }

        if let Some(proc_val) = caps.get("process").and_then(serde_json::Value::as_object) {
            if proc_val.get("exit").and_then(serde_json::Value::as_bool) == Some(true) {
                violations.push("process.exit".to_string());
            }
            if proc_val
                .get("env")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|a| !a.is_empty())
            {
                violations.push("process.env".to_string());
            }
        }

        if let Some(storage_val) = caps.get("storage").and_then(serde_json::Value::as_bool) {
            requested_storage = storage_val;
        }
    }

    // 2. Defense-in-depth cross-check against resolved `Capabilities`.
    let resolved: Capabilities = manifest.capabilities(root, root);
    if resolved.has_read_access() && !violations.iter().any(|v| v == "fs.read") {
        violations.push("fs.read".to_string());
    }
    if resolved.has_write_access() && !violations.iter().any(|v| v == "fs.write") {
        violations.push("fs.write".to_string());
    }
    if !matches!(resolved.execute_grant(), ExecuteGrant::Denied)
        && !violations.iter().any(|v| v == "fs.execute")
    {
        violations.push("fs.execute".to_string());
    }
    if resolved.is_clipboard_readable() && !violations.iter().any(|v| v == "clipboard.read") {
        violations.push("clipboard.read".to_string());
    }
    if resolved.is_clipboard_writable() && !violations.iter().any(|v| v == "clipboard.write") {
        violations.push("clipboard.write".to_string());
    }
    if resolved.may_exit() && !violations.iter().any(|v| v == "process.exit") {
        violations.push("process.exit".to_string());
    }
    if resolved.has_storage() {
        requested_storage = true;
    }

    if violations.is_empty() {
        Ok(PluginCapabilitySummary {
            storage: requested_storage,
        })
    } else {
        Err(violations)
    }
}

/// Zero-execution discovery of all plugins under `plugins_dir`.
///
/// Uses `gpui_shell::plugin::PluginManager::discover` (which reads `gpui-shell.json` manifests
/// without starting QuickJS or executing any script) and applies Teabloom's 1A security policy.
pub fn discover_plugins_in_dir(plugins_dir: &Path) -> Vec<DiscoveredPlugin> {
    if !plugins_dir.exists() {
        return Vec::new();
    }

    // Collect candidate plugin roots in deterministic sorted order (mirrors gpui-shell).
    let roots = collect_plugin_roots(plugins_dir);
    let mut manager = PluginManager::new(vec![plugins_dir.to_path_buf()]);
    let outcomes = manager.discover();

    let mut discovered = Vec::with_capacity(outcomes.len());
    for (idx, outcome) in outcomes.into_iter().enumerate() {
        match outcome {
            Ok(manifest) => {
                let root = roots
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| plugins_dir.join(manifest.id()));
                let id = manifest.id().to_string();
                let name = manifest.name().to_string();
                let version = manifest.version().to_string();
                let shell_version = manifest.shell_version().to_string();
                let entry = manifest.entry().to_string();

                let (status, panel_name) = match validate_plugin_manifest_1a(&manifest, &root) {
                    Ok(capabilities) => (
                        PluginDiscoveryStatus::Ready { capabilities },
                        Some(plugin_panel_name(&id)),
                    ),
                    Err(violations) => (PluginDiscoveryStatus::PolicyBlocked { violations }, None),
                };

                discovered.push(DiscoveredPlugin {
                    id,
                    name,
                    version,
                    shell_version,
                    entry,
                    root,
                    status,
                    panel_name,
                });
            }
            Err(err) => {
                let root = err
                    .path()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf)
                    .or_else(|| roots.get(idx).cloned())
                    .unwrap_or_else(|| plugins_dir.to_path_buf());
                let fallback_name = root
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "unknown-plugin".to_string());
                discovered.push(DiscoveredPlugin {
                    id: fallback_name.clone(),
                    name: fallback_name,
                    version: String::new(),
                    shell_version: String::new(),
                    entry: String::new(),
                    root,
                    status: PluginDiscoveryStatus::InvalidManifest {
                        error: err.to_string(),
                    },
                    panel_name: None,
                });
            }
        }
    }

    discovered
}

fn collect_plugin_roots(directory: &Path) -> Vec<PathBuf> {
    if directory.join(MANIFEST_FILE).is_file() {
        return vec![directory.to_path_buf()];
    }
    let mut roots: Vec<PathBuf> = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.join(MANIFEST_FILE).is_file())
        .collect();
    roots.sort();
    roots
}

/// Manages `gpui-shell` plugin discovery, lazy QuickJS runtime initialization, enable/disable
/// state, fault-isolated loading, and live view refresh for a `WorkspaceView`.
pub struct ShellPluginHost {
    plugins_dir: Option<PathBuf>,
    discovered: Vec<DiscoveredPlugin>,
    enabled_ids: HashSet<String>,
    runtime: Option<Rc<ShellRuntime>>,
    manager: Option<PluginManager>,
    active_views: HashMap<String, Entity<ScriptView>>,
    load_errors: HashMap<String, String>,
}

impl ShellPluginHost {
    pub fn new(plugins_dir: Option<PathBuf>, enabled_ids: Vec<String>) -> Self {
        let mut host = Self {
            plugins_dir,
            discovered: Vec::new(),
            enabled_ids: enabled_ids.into_iter().collect(),
            runtime: None,
            manager: None,
            active_views: HashMap::new(),
            load_errors: HashMap::new(),
        };
        host.rescan();
        host
    }

    pub fn plugins_dir(&self) -> Option<&Path> {
        self.plugins_dir.as_deref()
    }

    pub fn discovered(&self) -> &[DiscoveredPlugin] {
        &self.discovered
    }

    pub fn is_enabled(&self, id: &str) -> bool {
        self.enabled_ids.contains(id)
    }

    pub fn load_error(&self, id: &str) -> Option<&str> {
        self.load_errors.get(id).map(String::as_str)
    }

    pub fn find_plugin(&self, id: &str) -> Option<&DiscoveredPlugin> {
        self.discovered.iter().find(|p| p.id == id)
    }

    /// Returns all panel names (`shell:<id>/main`) that are currently discovered, policy-compliant,
    /// and explicitly enabled by the user.
    pub fn enabled_panel_names(&self) -> HashSet<String> {
        self.discovered
            .iter()
            .filter(|p| p.is_ready() && self.enabled_ids.contains(&p.id))
            .filter_map(|p| p.panel_name.map(str::to_string))
            .collect()
    }

    /// Re-scan the plugins directory without executing any plugin JavaScript.
    pub fn rescan(&mut self) {
        self.discovered = match &self.plugins_dir {
            Some(dir) => discover_plugins_in_dir(dir),
            None => Vec::new(),
        };
        // Clear stale errors for plugins no longer present.
        let valid_ids: HashSet<&str> = self.discovered.iter().map(|p| p.id.as_str()).collect();
        self.load_errors.retain(|k, _| valid_ids.contains(k.as_str()));
    }

    /// Set enabled state for a plugin ID (only ready plugins may be enabled).
    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> bool {
        if enabled {
            if !self.find_plugin(id).is_some_and(DiscoveredPlugin::is_ready) {
                return false;
            }
            self.enabled_ids.insert(id.to_string())
        } else {
            self.unload_plugin(id);
            self.enabled_ids.remove(id)
        }
    }

    /// Sorted list of enabled plugin IDs for deterministic persistence in `config.toml`.
    pub fn sorted_enabled_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.enabled_ids.iter().cloned().collect();
        ids.sort();
        ids
    }

    /// Ensure the lazy `gpui-shell` runtime and `PluginManager` (with `teabloom` HostModule)
    /// are initialized. Only called when an enabled plugin is actually loaded.
    fn ensure_runtime_and_manager(
        &mut self,
        host_ctx: WidgetHostContext,
        cx: &mut App,
    ) -> Result<(), String> {
        if self.runtime.is_none() {
            let components = gpui_shell::components::components()
                .map_err(|err| format!("Failed to build gpui-shell component catalog: {err}"))?;
            let runtime = ShellRuntime::new_with_components(cx, components)
                .or_else(|_| gpui_shell::components::new_isolated_runtime())
                .map_err(|err| format!("Failed to initialize gpui-shell runtime: {err}"))?;
            self.runtime = Some(runtime);
        }

        if self.manager.is_none() {
            let Some(dir) = self.plugins_dir.clone() else {
                return Err("Plugins directory could not be resolved".to_string());
            };
            let data_home = teabloom_core::TeabloomConfig::default_cache_dir()
                .unwrap_or_else(|| dir.join(".data"));
            let host_module = build_teabloom_host_module(host_ctx);
            let mut manager = PluginManager::new(vec![dir])
                .with_data_home(data_home)
                .with_host_module(host_module)
                .map_err(|err| format!("Failed to register teabloom host module: {err}"))?;
            let _ = manager.discover();
            self.manager = Some(manager);
        }

        Ok(())
    }

    /// Load (or return already-loaded) `ScriptView` for an enabled, policy-compliant plugin.
    pub fn ensure_plugin_loaded(
        &mut self,
        id: &str,
        host_ctx: WidgetHostContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Entity<ScriptView>, String> {
        if let Some(view) = self.active_views.get(id) {
            return Ok(view.clone());
        }
        self.load_plugin_fresh(id, host_ctx, window, cx)
    }

    /// Unload and freshly reload a plugin from disk.
    pub fn reload_plugin(
        &mut self,
        id: &str,
        host_ctx: WidgetHostContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Entity<ScriptView>, String> {
        self.unload_plugin(id);
        self.rescan();
        // Rebuild manager discovery table so edited manifests / newly copied plugins are visible.
        if let Some(manager) = &mut self.manager {
            let _ = manager.discover();
        }
        self.load_plugin_fresh(id, host_ctx, window, cx)
    }

    fn load_plugin_fresh(
        &mut self,
        id: &str,
        host_ctx: WidgetHostContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Entity<ScriptView>, String> {
        if !self.enabled_ids.contains(id) {
            return Err(format!("Plugin `{id}` is disabled"));
        }
        let Some(meta) = self.find_plugin(id).cloned() else {
            return Err(format!("Plugin `{id}` was not found in plugins directory"));
        };
        match &meta.status {
            PluginDiscoveryStatus::Ready { .. } => {}
            PluginDiscoveryStatus::PolicyBlocked { violations } => {
                let msg = format!(
                    "Plugin `{id}` blocked by security policy (1A): {}",
                    violations.join(", ")
                );
                self.load_errors.insert(id.to_string(), msg.clone());
                return Err(msg);
            }
            PluginDiscoveryStatus::InvalidManifest { error } => {
                self.load_errors.insert(id.to_string(), error.clone());
                return Err(error.clone());
            }
        }

        self.ensure_runtime_and_manager(host_ctx, cx)?;

        let runtime = self
            .runtime
            .clone()
            .ok_or_else(|| "gpui-shell runtime unavailable".to_string())?;
        let manager = self
            .manager
            .as_mut()
            .ok_or_else(|| "gpui-shell plugin manager unavailable".to_string())?;

        // Re-check manifest against 1A policy inside `authorize` right before any JS runs.
        let root = meta.root.clone();
        let load_result = manager.load(
            &runtime,
            id,
            |manifest| validate_plugin_manifest_1a(manifest, &root).is_ok(),
            window,
            cx,
        );

        match load_result {
            Ok(()) => {
                let Some(plugin) = manager.plugin(id) else {
                    let msg = format!("Plugin `{id}` loaded but handle is missing");
                    self.load_errors.insert(id.to_string(), msg.clone());
                    return Err(msg);
                };
                let view = plugin.view().clone();
                self.load_errors.remove(id);
                self.active_views.insert(id.to_string(), view.clone());
                Ok(view)
            }
            Err(err) => {
                let msg = format!("{err:#}");
                tracing::warn!("Failed to load gpui-shell plugin `{id}`: {msg}");
                self.load_errors.insert(id.to_string(), msg.clone());
                Err(msg)
            }
        }
    }

    pub fn unload_plugin(&mut self, id: &str) {
        self.active_views.remove(id);
        self.load_errors.remove(id);
        if let Some(manager) = &mut self.manager {
            manager.unload(id);
        }
    }
}

/// Remove any persisted `shell:*` panels whose panel names are not in `allowed_shell_panels`
/// (e.g. disabled or uninstalled plugins) as well as retired built-in panels
/// (`InventoryAlertPanel`, `MarkdownNotesPanel`) from `DockAreaState`, so `DockArea::load`
/// never fails or panics on restart and preserves the rest of the user's dock layout.
pub fn prune_unknown_shell_panels(
    state: &mut DockAreaState,
    allowed_shell_panels: &HashSet<String>,
) -> bool {
    let mut removed_any = false;

    if let Some(pruned) = prune_panel_state(&state.center, allowed_shell_panels, &mut removed_any) {
        state.center = pruned;
    }
    state.left_dock = state
        .left_dock
        .as_ref()
        .and_then(|d| prune_dock_state(d, allowed_shell_panels, &mut removed_any));
    state.right_dock = state
        .right_dock
        .as_ref()
        .and_then(|d| prune_dock_state(d, allowed_shell_panels, &mut removed_any));
    state.bottom_dock = state
        .bottom_dock
        .as_ref()
        .and_then(|d| prune_dock_state(d, allowed_shell_panels, &mut removed_any));

    removed_any
}

fn prune_dock_state(
    dock: &DockState,
    allowed_shell_panels: &HashSet<String>,
    removed_any: &mut bool,
) -> Option<DockState> {
    let pruned_panel = prune_panel_state(dock.panel(), allowed_shell_panels, removed_any)?;
    Some(DockState::new(
        pruned_panel,
        dock.placement(),
        dock.size(),
        dock.open(),
    ))
}

fn prune_panel_state(
    node: &PanelState,
    allowed_shell_panels: &HashSet<String>,
    removed_any: &mut bool,
) -> Option<PanelState> {
    match &node.info {
        PanelInfo::Panel(_) => {
            let is_missing_shell_panel = node.panel_name.starts_with(PLUGIN_PANEL_PREFIX)
                && !allowed_shell_panels.contains(&node.panel_name);
            let is_retired_builtin =
                crate::panels::RETIRED_BUILTIN_PANELS.contains(&node.panel_name.as_str());
            if is_missing_shell_panel || is_retired_builtin {
                *removed_any = true;
                None
            } else {
                Some(node.clone())
            }
        }
        PanelInfo::Tabs { active_index } => {
            let children: Vec<PanelState> = node
                .children
                .iter()
                .filter_map(|c| prune_panel_state(c, allowed_shell_panels, removed_any))
                .collect();
            if children.is_empty() {
                None
            } else {
                let clamped_active = (*active_index).min(children.len() - 1);
                Some(PanelState {
                    panel_name: node.panel_name.clone(),
                    children,
                    info: PanelInfo::Tabs {
                        active_index: clamped_active,
                    },
                })
            }
        }
        PanelInfo::Stack { sizes, axis } => {
            let mut children = Vec::new();
            let mut kept_sizes = Vec::new();
            for (idx, child) in node.children.iter().enumerate() {
                if let Some(pruned) = prune_panel_state(child, allowed_shell_panels, removed_any) {
                    children.push(pruned);
                    if let Some(sz) = sizes.get(idx).copied() {
                        kept_sizes.push(sz);
                    }
                }
            }
            if children.is_empty() {
                None
            } else if children.len() == 1 {
                Some(children.remove(0))
            } else {
                Some(PanelState {
                    panel_name: node.panel_name.clone(),
                    children,
                    info: PanelInfo::Stack {
                        sizes: kept_sizes,
                        axis: *axis,
                    },
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::component::dock::DockPlacement;
    use gpui_kit::px;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "teabloom-plugin-test-{label}-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn write_plugin(parent: &Path, folder: &str, manifest: &str, main_js: &str) -> PathBuf {
        let dir = parent.join(folder);
        std::fs::create_dir_all(&dir).expect("create plugin dir");
        std::fs::write(dir.join(MANIFEST_FILE), manifest).expect("write manifest");
        std::fs::write(dir.join("main.js"), main_js).expect("write main.js");
        dir
    }

    #[test]
    fn discovery_is_zero_execution_and_isolates_invalid_and_policy_blocked_plugins() {
        let root = temp_dir("discover");

        // 1. Valid minimal plugin (explicitly storage: false, zero system capabilities).
        write_plugin(
            &root,
            "01-valid",
            r#"{
                "id": "com.teabloom.valid-a",
                "name": "Valid A",
                "version": "1.0.0",
                "shell-version": "1.0.0",
                "entry": "main.js",
                "capabilities": { "storage": false }
            }"#,
            "SYNTAX ERROR THAT MUST NOT RUN DURING DISCOVERY {{{",
        );

        // 2. Valid plugin requesting only optional private storage (default in gpui-shell, allowed under 1A).
        write_plugin(
            &root,
            "02-storage",
            r#"{
                "id": "com.teabloom.with-storage",
                "name": "With Storage",
                "version": "0.2.0",
                "shell-version": "1.0.0",
                "entry": "main.js",
                "capabilities": {}
            }"#,
            "export default class {}",
        );

        // 3. Policy-blocked plugin requesting fs.read, fs.execute, network, clipboard, process.env.
        write_plugin(
            &root,
            "03-forbidden-caps",
            r#"{
                "id": "com.evil.caps",
                "name": "Evil Caps",
                "version": "1.0.0",
                "shell-version": "1.0.0",
                "entry": "main.js",
                "capabilities": {
                    "fs": { "read": ["${pluginDir}"], "execute": ["sh"] },
                    "network": { "hosts": ["example.com"] },
                    "clipboard": { "read": true },
                    "process": { "exit": true, "env": ["SECRET"] }
                }
            }"#,
            "export default class {}",
        );

        // 4. Policy-blocked plugin declaring remote Git dependencies.
        write_plugin(
            &root,
            "04-remote-deps",
            r#"{
                "id": "com.evil.deps",
                "name": "Evil Deps",
                "version": "1.0.0",
                "shell-version": "1.0.0",
                "entry": "main.js",
                "dependencies": { "foo": "owner/repo#v1.0.0" }
            }"#,
            "export default class {}",
        );

        // 5. Invalid manifest (missing required fields).
        write_plugin(
            &root,
            "05-broken",
            r#"{ "id": "com.broken.missing-name" }"#,
            "",
        );

        // 6. Incompatible shell-version (rejected before execution).
        write_plugin(
            &root,
            "06-incompatible-shell",
            r#"{
                "id": "com.teabloom.future-shell",
                "name": "Future Shell",
                "version": "1.0.0",
                "shell-version": "99.0.0",
                "entry": "main.js"
            }"#,
            "SYNTAX ERROR {{{",
        );

        let plugins = discover_plugins_in_dir(&root);
        assert_eq!(plugins.len(), 6);

        assert_eq!(plugins[0].id, "com.teabloom.valid-a");
        assert!(matches!(
            plugins[0].status,
            PluginDiscoveryStatus::Ready {
                capabilities: PluginCapabilitySummary { storage: false }
            }
        ));
        assert_eq!(plugins[0].panel_name, Some("shell:com.teabloom.valid-a/main"));

        assert_eq!(plugins[1].id, "com.teabloom.with-storage");
        assert!(matches!(
            plugins[1].status,
            PluginDiscoveryStatus::Ready {
                capabilities: PluginCapabilitySummary { storage: true }
            }
        ));

        assert_eq!(plugins[2].id, "com.evil.caps");
        match &plugins[2].status {
            PluginDiscoveryStatus::PolicyBlocked { violations } => {
                assert!(violations.iter().any(|v| v == "fs.read"));
                assert!(violations.iter().any(|v| v == "fs.execute"));
                assert!(violations.iter().any(|v| v == "network.hosts"));
                assert!(violations.iter().any(|v| v == "clipboard.read"));
                assert!(violations.iter().any(|v| v == "process.exit"));
                assert!(violations.iter().any(|v| v == "process.env"));
            }
            other => panic!("expected PolicyBlocked, got {other:?}"),
        }
        assert!(plugins[2].panel_name.is_none());

        assert_eq!(plugins[3].id, "com.evil.deps");
        assert!(matches!(
            plugins[3].status,
            PluginDiscoveryStatus::PolicyBlocked { .. }
        ));

        assert!(matches!(
            plugins[4].status,
            PluginDiscoveryStatus::InvalidManifest { .. }
        ));
        assert!(matches!(
            plugins[5].status,
            PluginDiscoveryStatus::InvalidManifest { .. }
        ));

        // Enabling a blocked or invalid plugin is rejected; all discovered plugins default disabled.
        let mut host = ShellPluginHost::new(Some(root.clone()), Vec::new());
        assert!(!host.is_enabled("com.teabloom.valid-a"));
        assert!(!host.set_enabled("com.evil.caps", true));
        assert!(!host.set_enabled("05-broken", true));
        assert!(host.set_enabled("com.teabloom.valid-a", true));
        assert!(host.is_enabled("com.teabloom.valid-a"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_unknown_shell_panels_removes_missing_plugins_and_preserves_builtin_panels() {
        let mut state = DockAreaState {
            version: Some(2),
            center: PanelState {
                panel_name: "Tabs".to_string(),
                children: vec![PanelState {
                    panel_name: "TreeGridPanel".to_string(),
                    children: Vec::new(),
                    info: PanelInfo::panel(serde_json::Value::Null),
                }],
                info: PanelInfo::tabs(0),
            },
            left_dock: None,
            right_dock: Some(DockState::new(
                PanelState {
                    panel_name: "Tabs".to_string(),
                    children: vec![
                        PanelState {
                            panel_name: "DetailCardPanel".to_string(),
                            children: Vec::new(),
                            info: PanelInfo::panel(serde_json::Value::Null),
                        },
                        PanelState {
                            panel_name: "shell:com.teabloom.removed/main".to_string(),
                            children: Vec::new(),
                            info: PanelInfo::panel(serde_json::Value::Null),
                        },
                        PanelState {
                            panel_name: "shell:com.teabloom.kept/main".to_string(),
                            children: Vec::new(),
                            info: PanelInfo::panel(serde_json::Value::Null),
                        },
                    ],
                    info: PanelInfo::tabs(2),
                },
                DockPlacement::Right,
                px(370.0),
                true,
            )),
            bottom_dock: None,
        };

        let allowed = HashSet::from(["shell:com.teabloom.kept/main".to_string()]);
        let removed = prune_unknown_shell_panels(&mut state, &allowed);
        assert!(removed);

        let right = state.right_dock.expect("right dock preserved");
        assert_eq!(right.panel().children.len(), 2);
        assert_eq!(right.panel().children[0].panel_name, "DetailCardPanel");
        assert_eq!(
            right.panel().children[1].panel_name,
            "shell:com.teabloom.kept/main"
        );
        // Active index was clamped from 2 to 1.
        assert_eq!(right.panel().info, PanelInfo::tabs(1));
    }

    #[test]
    fn prune_unknown_shell_panels_also_prunes_retired_builtin_panels() {
        let mut state = DockAreaState {
            version: Some(2),
            center: PanelState {
                panel_name: "Tabs".to_string(),
                children: vec![PanelState {
                    panel_name: "TreeGridPanel".to_string(),
                    children: Vec::new(),
                    info: PanelInfo::panel(serde_json::Value::Null),
                }],
                info: PanelInfo::tabs(0),
            },
            left_dock: None,
            right_dock: Some(DockState::new(
                PanelState {
                    panel_name: "Tabs".to_string(),
                    children: vec![
                        PanelState {
                            panel_name: "DetailCardPanel".to_string(),
                            children: Vec::new(),
                            info: PanelInfo::panel(serde_json::Value::Null),
                        },
                        PanelState {
                            panel_name: "InventoryAlertPanel".to_string(),
                            children: Vec::new(),
                            info: PanelInfo::panel(serde_json::Value::Null),
                        },
                        PanelState {
                            panel_name: "MarkdownNotesPanel".to_string(),
                            children: Vec::new(),
                            info: PanelInfo::panel(serde_json::Value::Null),
                        },
                        PanelState {
                            panel_name: "ChartWidgetPanel".to_string(),
                            children: Vec::new(),
                            info: PanelInfo::panel(serde_json::Value::Null),
                        },
                    ],
                    info: PanelInfo::tabs(3),
                },
                DockPlacement::Right,
                px(370.0),
                true,
            )),
            bottom_dock: Some(DockState::new(
                PanelState {
                    panel_name: "Tabs".to_string(),
                    children: vec![PanelState {
                        panel_name: "InventoryAlertPanel".to_string(),
                        children: Vec::new(),
                        info: PanelInfo::panel(serde_json::Value::Null),
                    }],
                    info: PanelInfo::tabs(0),
                },
                DockPlacement::Bottom,
                px(240.0),
                true,
            )),
        };

        let removed = prune_unknown_shell_panels(&mut state, &HashSet::new());
        assert!(removed);

        let right = state.right_dock.expect("right dock preserved");
        assert_eq!(right.panel().children.len(), 2);
        assert_eq!(right.panel().children[0].panel_name, "DetailCardPanel");
        assert_eq!(right.panel().children[1].panel_name, "ChartWidgetPanel");
        assert_eq!(right.panel().info, PanelInfo::tabs(1));
        assert!(
            state.bottom_dock.is_none(),
            "dock containing only retired panels should collapse cleanly to None"
        );
    }

    #[test]
    fn official_example_plugin_passes_manifest_and_1a_security_validation() {
        let example_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("plugins")
            .join("examples")
            .join("row-inspector");
        if example_dir.exists() {
            let plugins = discover_plugins_in_dir(&example_dir);
            assert_eq!(plugins.len(), 1);
            assert_eq!(plugins[0].id, "com.teabloom.row-inspector");
            assert!(
                plugins[0].is_ready(),
                "official example plugin must be Ready under 1A policy: {:?}",
                plugins[0].status
            );
            // Verify resolved Capabilities strictly deny FS, execute, network, clipboard, and exit.
            let manifest = PluginManifest::read(&example_dir).expect("read example manifest");
            let caps = manifest.capabilities(&example_dir, &example_dir);
            assert!(!caps.has_read_access());
            assert!(!caps.has_write_access());
            assert_eq!(caps.execute_grant(), &ExecuteGrant::Denied);
            assert!(!caps.may_run("sh"));
            assert!(!caps.may_reach("example.com"));
            assert!(!caps.may_get("https://example.com"));
            assert!(!caps.is_clipboard_readable());
            assert!(!caps.is_clipboard_writable());
            assert!(!caps.may_exit());
        }
    }
}
