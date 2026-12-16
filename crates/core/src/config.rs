use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::storage::StorageConfig;

static CONFIG_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Storage backend kind for a configured workspace profile.
///
/// Additional variants (e.g. local single-file SQLite in P2-1b) can be added here
/// without breaking existing `config.toml` files.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceKind {
    #[default]
    Postgres,
}

/// A named connection profile in `config.toml` (`[[workspaces]]`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceProfile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub kind: WorkspaceKind,
    #[serde(default)]
    pub database_url: String,
    /// Optional per-workspace operator display name written into `AuditContext.detail`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_name: Option<String>,
}

/// Validate that a PostgreSQL connection URL is non-empty and uses `postgres://` or `postgresql://`.
pub fn validate_postgres_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::ConfigMissing(
            "PostgreSQL connection URL cannot be empty".to_string(),
        ));
    }
    if !trimmed.starts_with("postgres://") && !trimmed.starts_with("postgresql://") {
        return Err(CoreError::InvalidValue {
            column: "database_url".to_string(),
            expected: "postgres://... or postgresql://...".to_string(),
            detail: "URL must start with postgres:// or postgresql://".to_string(),
        });
    }
    Ok(trimmed.to_string())
}

/// Redact any embedded password in a database URL so it is safe for UI, logs, and errors.
pub fn redact_database_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(mut parsed) = url::Url::parse(trimmed) {
        if parsed.password().is_some() {
            let _ = parsed.set_password(Some("***"));
        }
        return parsed.to_string();
    }
    // Fallback heuristic if the URL is partially typed or contains unescaped characters:
    // mask anything between `scheme://user:` and the last `@`.
    if let Some(scheme_idx) = trimmed.find("://") {
        let after_scheme = &trimmed[scheme_idx + 3..];
        if let Some(at_idx) = after_scheme.rfind('@') {
            let userinfo = &after_scheme[..at_idx];
            if let Some(colon_idx) = userinfo.find(':') {
                let user = &userinfo[..colon_idx];
                let rest = &after_scheme[at_idx..];
                return format!("{}://{user}:***{rest}", &trimmed[..scheme_idx]);
            }
        }
    }
    trimmed.to_string()
}

/// Format a credential-free display target (`host[:port]/database`) for workspace lists and badges.
pub fn display_database_target(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(parsed) = url::Url::parse(trimmed) {
        let host = parsed.host_str().unwrap_or("localhost");
        let db = parsed.path().trim_start_matches('/');
        let host_port = match parsed.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        };
        if db.is_empty() {
            return host_port;
        }
        return format!("{host_port}/{db}");
    }
    redact_database_url(trimmed)
}

/// Scrub any embedded password from a database error message before displaying in UI or stderr.
pub fn sanitize_database_error(err_msg: &str, raw_url: &str) -> String {
    let mut out = err_msg.to_string();
    let trimmed = raw_url.trim();
    if !trimmed.is_empty() {
        let redacted = redact_database_url(trimmed);
        if out.contains(trimmed) {
            out = out.replace(trimmed, &redacted);
        }
        if let Ok(parsed) = url::Url::parse(trimmed)
            && let Some(pw) = parsed.password()
            && !pw.is_empty()
            && out.contains(pw)
        {
            out = out.replace(pw, "***");
        }
    }
    out
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeabloomConfig {
    #[serde(default)]
    pub database_url: String,
    /// Active workspace profile id when `workspaces` is populated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_workspace_id: Option<String>,
    /// Global default operator display name written into `AuditContext.detail`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_name: Option<String>,
    /// Named multi-workspace connection profiles (`[[workspaces]]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspaces: Vec<WorkspaceProfile>,
    /// Optional UI locale override: `"system"` (or omitted), `"en"`, `"zh-CN"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
    /// Optional UI appearance override: `"system"` (or omitted), `"light"`, `"dark"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    /// Optional release update channel: `"stable"` (default) or `"nightly"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_channel: Option<String>,
    /// Whether to silently check for updates on startup (~5s delay, 24h throttle). Defaults to `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_check_updates: Option<bool>,
    /// RFC 3339 UTC timestamp of the last completed update check (used for 24h startup throttling).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_update_check_at: Option<String>,
    /// Whether the user has dismissed the first-launch Welcome & Templates screen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub welcome_dismissed: Option<bool>,
    /// Whether the user has completed or skipped the 4-step interactive onboarding guide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onboarding_completed: Option<bool>,
    /// Optional S3-compatible object storage configuration for attachment columns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<StorageConfig>,
    /// Plugin IDs explicitly enabled by the user (discovered plugins default to disabled).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enabled_plugins: Vec<String>,
}

/// Persisted software-update preferences loaded from `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatePreferences {
    pub channel: Option<String>,
    pub auto_check: bool,
    pub last_checked_at: Option<String>,
}

impl Default for UpdatePreferences {
    fn default() -> Self {
        Self {
            channel: None,
            auto_check: true,
            last_checked_at: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum ConfigSource {
    EnvVar,
    File(PathBuf),
}

impl TeabloomConfig {
    /// Preferred config file path (`~/.config/teabloom/config.toml`).
    pub fn default_config_path() -> Option<PathBuf> {
        dirs::home_dir().map(|home| home.join(".config").join("teabloom").join("config.toml"))
    }

    /// Fallback OS config directory path (e.g. `~/Library/Application Support/teabloom/config.toml`).
    pub fn os_config_path() -> Option<PathBuf> {
        dirs::config_dir().map(|dir| dir.join("teabloom").join("config.toml"))
    }

    /// Default local disk cache root directory (e.g. `~/Library/Caches/teabloom` on macOS,
    /// `~/.cache/teabloom` on Linux).
    pub fn default_cache_dir() -> Option<PathBuf> {
        dirs::cache_dir()
            .map(|dir| dir.join("teabloom"))
            .or_else(|| dirs::home_dir().map(|home| home.join(".cache").join("teabloom")))
    }

    /// Default local plugins directory (`~/.config/teabloom/plugins`), with optional
    /// `TEABLOOM_PLUGINS_DIR` environment variable override (supports `~/` expansion).
    pub fn default_plugins_dir() -> Option<PathBuf> {
        Self::resolve_plugins_dir(
            std::env::var("TEABLOOM_PLUGINS_DIR").ok().as_deref(),
            dirs::home_dir().as_deref(),
        )
    }

    /// Resolve the plugins directory given an optional `TEABLOOM_PLUGINS_DIR` override and home dir.
    pub fn resolve_plugins_dir(
        env_override: Option<&str>,
        home_dir: Option<&Path>,
    ) -> Option<PathBuf> {
        if let Some(raw) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
            if raw == "~" {
                return home_dir.map(Path::to_path_buf);
            }
            if let Some(rel) = raw.strip_prefix("~/") {
                return home_dir.map(|home| home.join(rel.trim_start_matches('/')));
            }
            return Some(PathBuf::from(raw));
        }
        home_dir.map(|home| home.join(".config").join("teabloom").join("plugins"))
    }

    /// Returns the trimmed `DATABASE_URL` environment variable if set and non-empty.
    pub fn env_database_url() -> Option<String> {
        std::env::var("DATABASE_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    /// Default local SQLite database file path
    /// (`dirs::data_local_dir()/teabloom/workspace.db`, falling back to
    /// `~/.config/teabloom/workspace.db`).
    pub fn default_sqlite_path() -> Option<PathBuf> {
        dirs::data_local_dir()
            .map(|dir| dir.join("teabloom").join("workspace.db"))
            .or_else(|| {
                dirs::home_dir()
                    .map(|home| home.join(".config").join("teabloom").join("workspace.db"))
            })
    }

    /// Build a `sqlite://<path>` connection URI from a filesystem path.
    pub fn sqlite_url_for_path(path: &Path) -> String {
        format!("sqlite://{}", path.to_string_lossy())
    }

    /// Returns `true` if `url` targets a SQLite backend (`sqlite://...` or `sqlite::memory:`).
    pub fn is_sqlite_url(url: &str) -> bool {
        let trimmed = url.trim();
        trimmed == "sqlite::memory:" || trimmed.starts_with("sqlite://")
    }

    /// Returns `true` if `url` targets a PostgreSQL backend (`postgres://...` or `postgresql://...`).
    pub fn is_postgres_url(url: &str) -> bool {
        let trimmed = url.trim();
        trimmed.starts_with("postgres://") || trimmed.starts_with("postgresql://")
    }

    /// Resolve and validate a `sqlite://` or `sqlite::memory:` URL into an optional expanded path.
    ///
    /// - Returns `Ok(None)` for `sqlite::memory:`.
    /// - Expands leading `~/` against the user's home directory.
    /// - Rejects empty paths, bare `~`, trailing path separators, or existing directory paths.
    pub fn resolve_sqlite_path(url: &str) -> Result<Option<PathBuf>> {
        let trimmed = url.trim();
        if trimmed == "sqlite::memory:" {
            return Ok(None);
        }
        let Some(raw_rest) = trimmed.strip_prefix("sqlite://") else {
            return Err(CoreError::InvalidValue {
                column: "database_url".to_string(),
                expected: "sqlite://<path> or sqlite::memory:".to_string(),
                detail: "SQLite URL must start with sqlite:// or equal sqlite::memory:".to_string(),
            });
        };
        let raw_path = raw_rest.split('?').next().unwrap_or("").trim();
        if raw_path.is_empty() {
            return Err(CoreError::InvalidValue {
                column: "database_url".to_string(),
                expected: "sqlite://<path>".to_string(),
                detail: "SQLite database path cannot be empty".to_string(),
            });
        }
        if raw_path == ":memory:" {
            return Ok(None);
        }
        if raw_path.ends_with('/') || raw_path.ends_with('\\') {
            return Err(CoreError::InvalidValue {
                column: "database_url".to_string(),
                expected: "sqlite://<file-path>".to_string(),
                detail: "SQLite database path must point to a file, not a directory".to_string(),
            });
        }

        let expanded = if raw_path == "~" {
            return Err(CoreError::InvalidValue {
                column: "database_url".to_string(),
                expected: "sqlite://~/path/to/workspace.db".to_string(),
                detail: "SQLite database path must point to a file, not a directory".to_string(),
            });
        } else if let Some(rel) = raw_path.strip_prefix("~/") {
            let rel = rel.trim_start_matches('/');
            if rel.is_empty() {
                return Err(CoreError::InvalidValue {
                    column: "database_url".to_string(),
                    expected: "sqlite://~/path/to/workspace.db".to_string(),
                    detail: "SQLite database path must point to a file, not a directory"
                        .to_string(),
                });
            }
            let home = dirs::home_dir().ok_or_else(|| {
                CoreError::ConfigMissing(
                    "Could not determine user home directory to expand `~/`".to_string(),
                )
            })?;
            home.join(rel)
        } else {
            PathBuf::from(raw_path)
        };

        if expanded.as_os_str().is_empty()
            || expanded.file_name().is_none()
            || (expanded.exists() && expanded.is_dir())
        {
            return Err(CoreError::InvalidValue {
                column: "database_url".to_string(),
                expected: "sqlite://<file-path>".to_string(),
                detail: format!(
                    "SQLite database path `{}` must be a file path, not a directory",
                    expanded.display()
                ),
            });
        }

        Ok(Some(expanded))
    }

    /// Short human-friendly filename label for status bar display (e.g. `workspace.db` or `:memory:`).
    pub fn sqlite_display_name(url: &str) -> String {
        match Self::resolve_sqlite_path(url) {
            Ok(Some(path)) => path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| path.display().to_string()),
            Ok(None) => ":memory:".to_string(),
            Err(_) => url.trim().to_string(),
        }
    }

    /// Returns the trimmed `TEABLOOM_WORKSPACE` environment variable if set and non-empty.
    pub fn env_workspace_selector() -> Option<String> {
        std::env::var("TEABLOOM_WORKSPACE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    /// Validate that `database_url` (or the active workspace's URL) is a supported PostgreSQL or
    /// SQLite connection string.
    pub fn validate(&self) -> Result<String> {
        let candidate = self
            .resolved_database_url()
            .unwrap_or_else(|| self.database_url.clone());
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            return Err(CoreError::ConfigMissing(
                "Database connection URL cannot be empty".to_string(),
            ));
        }
        if Self::is_postgres_url(trimmed) {
            return Ok(trimmed.to_string());
        }
        if Self::is_sqlite_url(trimmed) {
            return match Self::resolve_sqlite_path(trimmed)? {
                Some(path) => Ok(Self::sqlite_url_for_path(&path)),
                None => Ok("sqlite::memory:".to_string()),
            };
        }
        Err(CoreError::InvalidValue {
            column: "database_url".to_string(),
            expected: "postgres://..., postgresql://..., sqlite://..., or sqlite::memory:"
                .to_string(),
            detail: "URL must start with postgres://, postgresql://, or sqlite://".to_string(),
        })
    }

    /// Return the effective list of workspace profiles, transparently upgrading a legacy
    /// single-`database_url` config into a `"default"` (`Default`) workspace profile.
    pub fn effective_workspaces(&self) -> Vec<WorkspaceProfile> {
        if !self.workspaces.is_empty() {
            return self.workspaces.clone();
        }
        let trimmed = self.database_url.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        vec![WorkspaceProfile {
            id: "default".to_string(),
            name: "Default".to_string(),
            kind: WorkspaceKind::Postgres,
            database_url: trimmed.to_string(),
            actor_name: None,
        }]
    }

    /// Return the currently active workspace profile, falling back to the first profile if
    /// `active_workspace_id` is unset or points to a removed profile.
    pub fn active_workspace(&self) -> Option<WorkspaceProfile> {
        let list = self.effective_workspaces();
        if list.is_empty() {
            return None;
        }
        if let Some(active_id) = self
            .active_workspace_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && let Some(found) = list.iter().find(|w| w.id == active_id)
        {
            return Some(found.clone());
        }
        list.into_iter().next()
    }

    /// Resolve the active PostgreSQL `database_url` from the active workspace profile or
    /// legacy top-level `database_url`.
    pub fn resolved_database_url(&self) -> Option<String> {
        if let Some(ws) = self.active_workspace() {
            let trimmed = ws.database_url.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        let trimmed = self.database_url.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
        None
    }

    /// Find a workspace profile by exact `id` first, then case-insensitive `name`.
    pub fn find_workspace(&self, id_or_name: &str) -> Option<WorkspaceProfile> {
        let needle = id_or_name.trim();
        if needle.is_empty() {
            return None;
        }
        let list = self.effective_workspaces();
        if let Some(exact) = list.iter().find(|w| w.id == needle) {
            return Some(exact.clone());
        }
        let lower = needle.to_lowercase();
        list.into_iter().find(|w| w.name.to_lowercase() == lower)
    }

    /// Resolve the effective operator name (`actor_name`) for a workspace (or active workspace),
    /// falling back to the global `actor_name` preference.
    pub fn effective_actor_name(&self, workspace_id: Option<&str>) -> Option<String> {
        let ws = workspace_id
            .and_then(|id| self.find_workspace(id))
            .or_else(|| self.active_workspace());
        if let Some(name) = ws
            .and_then(|w| w.actor_name)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            return Some(name);
        }
        self.actor_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    /// Materialize a legacy top-level `database_url` into `self.workspaces` so subsequent
    /// multi-workspace mutations never lose the original connection.
    pub fn ensure_migrated_workspaces(&mut self) {
        if self.workspaces.is_empty() {
            let trimmed = self.database_url.trim();
            if !trimmed.is_empty() {
                self.workspaces.push(WorkspaceProfile {
                    id: "default".to_string(),
                    name: "Default".to_string(),
                    kind: WorkspaceKind::Postgres,
                    database_url: trimmed.to_string(),
                    actor_name: None,
                });
                if self
                    .active_workspace_id
                    .as_deref()
                    .map(str::trim)
                    .is_none_or(str::is_empty)
                {
                    self.active_workspace_id = Some("default".to_string());
                }
            }
        }
    }

    /// Create or update a named workspace profile with name uniqueness and PostgreSQL URL checks.
    pub fn upsert_workspace(
        &mut self,
        edit_id: Option<&str>,
        name: &str,
        database_url: &str,
        actor_name: Option<&str>,
        set_active: bool,
    ) -> Result<WorkspaceProfile> {
        self.ensure_migrated_workspaces();

        let clean_name = name.trim();
        if clean_name.is_empty() {
            return Err(CoreError::InvalidValue {
                column: "workspace_name".to_string(),
                expected: "non-empty workspace name".to_string(),
                detail: "Workspace name cannot be empty".to_string(),
            });
        }
        let clean_url = validate_postgres_url(database_url)?;
        let clean_actor = actor_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let name_lower = clean_name.to_lowercase();
        let duplicate = self.workspaces.iter().any(|w| {
            w.name.to_lowercase() == name_lower && edit_id.is_none_or(|id| w.id != id)
        });
        if duplicate {
            return Err(CoreError::InvalidValue {
                column: "workspace_name".to_string(),
                expected: "unique workspace name".to_string(),
                detail: format!("Workspace `{clean_name}` already exists"),
            });
        }

        let saved = if let Some(target_id) = edit_id {
            let Some(existing) = self.workspaces.iter_mut().find(|w| w.id == target_id) else {
                return Err(CoreError::ConfigMissing(format!(
                    "Workspace `{target_id}` not found"
                )));
            };
            existing.name = clean_name.to_string();
            existing.database_url = clean_url;
            existing.actor_name = clean_actor;
            existing.clone()
        } else {
            let new_id = generate_workspace_id(clean_name, &self.workspaces);
            let profile = WorkspaceProfile {
                id: new_id,
                name: clean_name.to_string(),
                kind: WorkspaceKind::Postgres,
                database_url: clean_url,
                actor_name: clean_actor,
            };
            self.workspaces.push(profile.clone());
            profile
        };

        if set_active || self.active_workspace_id.is_none() {
            self.active_workspace_id = Some(saved.id.clone());
        }
        self.sync_top_level_database_url();
        Ok(saved)
    }

    /// Switch the active workspace profile by `id` and sync the backward-compatible top-level
    /// `database_url`.
    pub fn set_active_workspace(&mut self, id: &str) -> Result<WorkspaceProfile> {
        self.ensure_migrated_workspaces();
        let Some(found) = self.workspaces.iter().find(|w| w.id == id).cloned() else {
            return Err(CoreError::ConfigMissing(format!(
                "Workspace `{id}` not found"
            )));
        };
        self.active_workspace_id = Some(found.id.clone());
        self.sync_top_level_database_url();
        Ok(found)
    }

    /// Delete a workspace profile by `id` from local config only (never touches remote databases).
    /// Returns the newly active workspace profile, or `None` if no workspaces remain.
    pub fn delete_workspace(&mut self, id: &str) -> Result<Option<WorkspaceProfile>> {
        self.ensure_migrated_workspaces();
        let before = self.workspaces.len();
        self.workspaces.retain(|w| w.id != id);
        if self.workspaces.len() == before {
            return Err(CoreError::ConfigMissing(format!(
                "Workspace `{id}` not found"
            )));
        }
        if self.active_workspace_id.as_deref() == Some(id) {
            self.active_workspace_id = self.workspaces.first().map(|w| w.id.clone());
        }
        self.sync_top_level_database_url();
        Ok(self.active_workspace())
    }

    fn sync_top_level_database_url(&mut self) {
        if let Some(active) = self.active_workspace() {
            self.database_url = active.database_url;
        } else {
            self.database_url.clear();
            self.active_workspace_id = None;
        }
    }

    /// Atomically persist this config (requiring a valid `database_url`) to
    /// `~/.config/teabloom/config.toml` with restrictive permissions (`0600` on Unix).
    /// Preserves existing optional preferences (`locale`, `theme`, updater settings, workspaces,
    /// `actor_name`, `storage`) when unset.
    pub fn save_to_default_path(&self) -> Result<PathBuf> {
        let path = Self::default_config_path().ok_or_else(|| {
            CoreError::ConfigMissing("Could not determine user home directory".to_string())
        })?;
        let mut merged = self.clone();
        if let Some(existing) = Self::load_preferences() {
            if merged.locale.is_none() {
                merged.locale = existing.locale;
            }
            if merged.theme.is_none() {
                merged.theme = existing.theme;
            }
            if merged.update_channel.is_none() {
                merged.update_channel = existing.update_channel;
            }
            if merged.auto_check_updates.is_none() {
                merged.auto_check_updates = existing.auto_check_updates;
            }
            if merged.last_update_check_at.is_none() {
                merged.last_update_check_at = existing.last_update_check_at;
            }
            if merged.welcome_dismissed.is_none() {
                merged.welcome_dismissed = existing.welcome_dismissed;
            }
            if merged.onboarding_completed.is_none() {
                merged.onboarding_completed = existing.onboarding_completed;
            }
            if merged.storage.is_none() {
                merged.storage = existing.storage;
            }
            if merged.actor_name.is_none() {
                merged.actor_name = existing.actor_name;
            }
            if merged.workspaces.is_empty() && !existing.workspaces.is_empty() {
                merged.workspaces = existing.workspaces;
                if merged.active_workspace_id.is_none() {
                    merged.active_workspace_id = existing.active_workspace_id;
                }
                // Keep the active workspace's URL aligned with the newly saved database_url.
                if let Some(active_id) = merged.active_workspace_id.clone()
                    && let Some(ws) = merged.workspaces.iter_mut().find(|w| w.id == active_id)
                    && !merged.database_url.trim().is_empty()
                {
                    ws.database_url = merged.database_url.trim().to_string();
                }
            }
            if merged.enabled_plugins.is_empty() {
                merged.enabled_plugins = existing.enabled_plugins;
            }
        }
        merged.save_to_path(&path)?;
        Ok(path)
    }

    /// Atomically persist this config (requiring a valid `database_url`) to an explicit path.
    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        let clean_url = self.validate()?;
        let normalized = Self {
            database_url: clean_url,
            active_workspace_id: self
                .active_workspace_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            actor_name: self
                .actor_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            workspaces: self.workspaces.clone(),
            locale: self
                .locale
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            theme: self
                .theme
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            update_channel: self
                .update_channel
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            auto_check_updates: self.auto_check_updates,
            last_update_check_at: self
                .last_update_check_at
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            welcome_dismissed: self.welcome_dismissed,
            onboarding_completed: self.onboarding_completed,
            storage: match &self.storage {
                Some(s) => Some(s.validated()?),
                None => None,
            },
            enabled_plugins: normalize_enabled_plugins(&self.enabled_plugins),
        };
        Self::write_raw_to_path(&normalized, path)
    }

    /// Atomically persist the workspace registry (`workspaces`, `active_workspace_id`, synced
    /// `database_url`, and `actor_name`) to `~/.config/teabloom/config.toml` while preserving all
    /// other preferences (works even when the last workspace was deleted).
    pub fn save_workspace_state(&self) -> Result<PathBuf> {
        let path = Self::default_config_path().ok_or_else(|| {
            CoreError::ConfigMissing("Could not determine user home directory".to_string())
        })?;
        self.save_workspace_state_to_path(&path)?;
        Ok(path)
    }

    pub fn save_workspace_state_to_path(&self, path: &Path) -> Result<()> {
        let mut on_disk = Self::load_raw_from_path(path).unwrap_or_default();
        on_disk.workspaces = self.workspaces.clone();
        on_disk.active_workspace_id = self
            .active_workspace_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        on_disk.actor_name = self
            .actor_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        on_disk.sync_top_level_database_url();
        Self::write_raw_to_path(&on_disk, path)
    }

    /// Atomically persist only the global `actor_name` preference to `~/.config/teabloom/config.toml`
    /// without requiring `database_url` (safe in Demo Mode too).
    pub fn save_actor_name(actor_name: Option<&str>) -> Result<PathBuf> {
        let path = Self::default_config_path().ok_or_else(|| {
            CoreError::ConfigMissing("Could not determine user home directory".to_string())
        })?;
        Self::save_actor_name_to_path(actor_name, &path)?;
        Ok(path)
    }

    pub fn save_actor_name_to_path(actor_name: Option<&str>, path: &Path) -> Result<()> {
        let mut cfg = Self::load_raw_from_path(path).unwrap_or_default();
        cfg.actor_name = actor_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Self::write_raw_to_path(&cfg, path)
    }

    /// Load the merged workspace registry and global preferences from config files (ignoring
    /// `DATABASE_URL` env var; returns `Default` if no config file exists yet).
    pub fn load_workspace_registry() -> Self {
        Self::load_preferences().unwrap_or_default()
    }

    /// Load the persisted list of explicitly enabled plugin IDs from `config.toml`.
    pub fn load_enabled_plugins() -> Vec<String> {
        Self::load_preferences()
            .map(|c| normalize_enabled_plugins(&c.enabled_plugins))
            .unwrap_or_default()
    }

    /// Atomically persist only `enabled_plugins` to `~/.config/teabloom/config.toml`
    /// without requiring `database_url` to be configured (safe in Demo Mode too).
    pub fn save_enabled_plugins(enabled: &[String]) -> Result<PathBuf> {
        let path = Self::default_config_path().ok_or_else(|| {
            CoreError::ConfigMissing("Could not determine user home directory".to_string())
        })?;
        Self::save_enabled_plugins_to_path(enabled, &path)?;
        Ok(path)
    }

    /// Atomically persist only `enabled_plugins` to an explicit path.
    pub fn save_enabled_plugins_to_path(enabled: &[String], path: &Path) -> Result<()> {
        let mut cfg = Self::load_raw_from_path(path).unwrap_or_default();
        cfg.enabled_plugins = normalize_enabled_plugins(enabled);
        Self::write_raw_to_path(&cfg, path)
    }
    /// Atomically persist only the UI `locale` preference to `~/.config/teabloom/config.toml`
    /// without requiring `database_url` to be configured (safe in Demo Mode too).
    pub fn save_locale_preference(locale: Option<&str>) -> Result<PathBuf> {
        let path = Self::default_config_path().ok_or_else(|| {
            CoreError::ConfigMissing("Could not determine user home directory".to_string())
        })?;
        Self::save_locale_preference_to_path(locale, &path)?;
        Ok(path)
    }

    /// Atomically persist only the UI `locale` preference to an explicit path.
    pub fn save_locale_preference_to_path(locale: Option<&str>, path: &Path) -> Result<()> {
        let mut cfg = Self::load_raw_from_path(path).unwrap_or_default();
        cfg.locale = locale
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Self::write_raw_to_path(&cfg, path)
    }

    /// Load the saved UI locale preference from `config.toml`, even when `DATABASE_URL` is set
    /// in the environment or `database_url` is empty.
    pub fn load_locale_preference() -> Option<String> {
        Self::load_preferences().and_then(|c| c.locale)
    }

    /// Atomically persist only the UI `theme` preference (`"system"`, `"light"`, `"dark"`)
    /// to `~/.config/teabloom/config.toml` without requiring `database_url`.
    pub fn save_theme_preference(theme: Option<&str>) -> Result<PathBuf> {
        let path = Self::default_config_path().ok_or_else(|| {
            CoreError::ConfigMissing("Could not determine user home directory".to_string())
        })?;
        Self::save_theme_preference_to_path(theme, &path)?;
        Ok(path)
    }

    pub fn save_theme_preference_to_path(theme: Option<&str>, path: &Path) -> Result<()> {
        let mut cfg = Self::load_raw_from_path(path).unwrap_or_default();
        cfg.theme = theme
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Self::write_raw_to_path(&cfg, path)
    }

    pub fn load_theme_preference() -> Option<String> {
        Self::load_preferences().and_then(|c| c.theme)
    }

    /// Atomically persist software-update preferences to `~/.config/teabloom/config.toml`
    /// without requiring `database_url` (safe in Demo Mode too).
    pub fn save_update_preferences(
        channel: Option<&str>,
        auto_check: Option<bool>,
        last_checked_at: Option<&str>,
    ) -> Result<PathBuf> {
        let path = Self::default_config_path().ok_or_else(|| {
            CoreError::ConfigMissing("Could not determine user home directory".to_string())
        })?;
        Self::save_update_preferences_to_path(channel, auto_check, last_checked_at, &path)?;
        Ok(path)
    }

    pub fn save_update_preferences_to_path(
        channel: Option<&str>,
        auto_check: Option<bool>,
        last_checked_at: Option<&str>,
        path: &Path,
    ) -> Result<()> {
        let mut cfg = Self::load_raw_from_path(path).unwrap_or_default();
        if let Some(ch) = channel {
            cfg.update_channel = Some(ch.trim().to_string()).filter(|s| !s.is_empty());
        }
        if let Some(enabled) = auto_check {
            cfg.auto_check_updates = Some(enabled);
        }
        if let Some(ts) = last_checked_at {
            cfg.last_update_check_at = Some(ts.trim().to_string()).filter(|s| !s.is_empty());
        }
        Self::write_raw_to_path(&cfg, path)
    }

    /// Load software-update preferences from `config.toml`, falling back to defaults
    /// (`stable` channel, `auto_check = true`).
    pub fn load_update_preferences() -> UpdatePreferences {
        Self::load_preferences()
            .map(|c| UpdatePreferences {
                channel: c.update_channel,
                auto_check: c.auto_check_updates.unwrap_or(true),
                last_checked_at: c.last_update_check_at,
            })
            .unwrap_or_default()
    }

    /// Atomically persist `welcome_dismissed` to `~/.config/teabloom/config.toml`
    /// without requiring `database_url` (safe in Demo Mode too).
    pub fn save_welcome_dismissed(dismissed: bool) -> Result<PathBuf> {
        let path = Self::default_config_path().ok_or_else(|| {
            CoreError::ConfigMissing("Could not determine user home directory".to_string())
        })?;
        Self::save_welcome_dismissed_to_path(dismissed, &path)?;
        Ok(path)
    }

    pub fn save_welcome_dismissed_to_path(dismissed: bool, path: &Path) -> Result<()> {
        let mut cfg = Self::load_raw_from_path(path).unwrap_or_default();
        cfg.welcome_dismissed = Some(dismissed);
        Self::write_raw_to_path(&cfg, path)
    }

    /// Load `welcome_dismissed` preference from `config.toml` (defaults to `false`).
    pub fn load_welcome_dismissed() -> bool {
        Self::load_preferences()
            .and_then(|c| c.welcome_dismissed)
            .unwrap_or(false)
    }

    /// Atomically persist `onboarding_completed` to `~/.config/teabloom/config.toml`
    /// without requiring `database_url` (safe in Demo Mode too).
    pub fn save_onboarding_completed(completed: bool) -> Result<PathBuf> {
        let path = Self::default_config_path().ok_or_else(|| {
            CoreError::ConfigMissing("Could not determine user home directory".to_string())
        })?;
        Self::save_onboarding_completed_to_path(completed, &path)?;
        Ok(path)
    }

    pub fn save_onboarding_completed_to_path(completed: bool, path: &Path) -> Result<()> {
        let mut cfg = Self::load_raw_from_path(path).unwrap_or_default();
        cfg.onboarding_completed = Some(completed);
        Self::write_raw_to_path(&cfg, path)
    }

    /// Load `onboarding_completed` preference from `config.toml` (defaults to `false`).
    pub fn load_onboarding_completed() -> bool {
        Self::load_preferences()
            .and_then(|c| c.onboarding_completed)
            .unwrap_or(false)
    }

    /// Atomically persist `[storage]` config to `~/.config/teabloom/config.toml` (`0600`)
    /// without overwriting `database_url` or other preferences.
    pub fn save_storage_config(storage: &StorageConfig) -> Result<PathBuf> {
        let path = Self::default_config_path().ok_or_else(|| {
            CoreError::ConfigMissing("Could not determine user home directory".to_string())
        })?;
        Self::save_storage_config_to_path(storage, &path)?;
        Ok(path)
    }

    pub fn save_storage_config_to_path(storage: &StorageConfig, path: &Path) -> Result<()> {
        let validated = storage.validated()?;
        let mut cfg = Self::load_raw_from_path(path).unwrap_or_default();
        cfg.storage = Some(validated);
        Self::write_raw_to_path(&cfg, path)
    }

    /// Atomically remove `[storage]` from `~/.config/teabloom/config.toml` while preserving
    /// all other fields (`database_url`, `locale`, `theme`, updater prefs, etc.).
    pub fn clear_storage_config() -> Result<PathBuf> {
        let path = Self::default_config_path().ok_or_else(|| {
            CoreError::ConfigMissing("Could not determine user home directory".to_string())
        })?;
        Self::clear_storage_config_to_path(&path)?;
        Ok(path)
    }

    pub fn clear_storage_config_to_path(path: &Path) -> Result<()> {
        if !path.is_file() {
            return Ok(());
        }
        let mut cfg = Self::load_raw_from_path(path).unwrap_or_default();
        cfg.storage = None;
        Self::write_raw_to_path(&cfg, path)
    }

    /// Load effective S3 storage configuration.
    ///
    /// Priority:
    /// 1. `TEABLOOM_S3_*` environment variables (`ConfigSource::EnvVar`)
    /// 2. `[storage]` section in `config.toml` (`ConfigSource::File(path)`)
    pub fn load_storage_config() -> Result<Option<(StorageConfig, ConfigSource)>> {
        if let Some(env_cfg) = StorageConfig::from_env()? {
            return Ok(Some((env_cfg, ConfigSource::EnvVar)));
        }
        for path in Self::config_candidates() {
            if path.is_file()
                && let Ok(cfg) = Self::load_raw_from_path(&path)
                && let Some(storage) = cfg.storage
            {
                return Ok(Some((storage.validated()?, ConfigSource::File(path))));
            }
        }
        Ok(None)
    }

    fn config_candidates() -> Vec<PathBuf> {
        let mut candidates = Vec::new();
        for path in [Self::default_config_path(), Self::os_config_path()]
            .into_iter()
            .flatten()
        {
            if !candidates.contains(&path) {
                candidates.push(path);
            }
        }
        candidates
    }

    /// Load raw preferences from the config file candidates (ignoring `DATABASE_URL` env var and
    /// allowing an empty `database_url`). Earlier candidates take precedence per preference field
    /// while falling back to later candidates for unset (`None`) fields.
    pub fn load_preferences() -> Option<Self> {
        Self::load_preferences_from_candidates(&Self::config_candidates())
    }

    fn load_preferences_from_candidates(candidates: &[PathBuf]) -> Option<Self> {
        let mut merged: Option<Self> = None;
        for path in candidates {
            if path.is_file()
                && let Ok(cfg) = Self::load_raw_from_path(path)
            {
                match &mut merged {
                    None => merged = Some(cfg),
                    Some(acc) => {
                        if acc.locale.is_none() {
                            acc.locale = cfg.locale;
                        }
                        if acc.theme.is_none() {
                            acc.theme = cfg.theme;
                        }
                        if acc.update_channel.is_none() {
                            acc.update_channel = cfg.update_channel;
                        }
                        if acc.auto_check_updates.is_none() {
                            acc.auto_check_updates = cfg.auto_check_updates;
                        }
                        if acc.last_update_check_at.is_none() {
                            acc.last_update_check_at = cfg.last_update_check_at;
                        }
                        if acc.welcome_dismissed.is_none() {
                            acc.welcome_dismissed = cfg.welcome_dismissed;
                        }
                        if acc.onboarding_completed.is_none() {
                            acc.onboarding_completed = cfg.onboarding_completed;
                        }
                        if acc.storage.is_none() {
                            acc.storage = cfg.storage;
                        }
                        if acc.actor_name.is_none() {
                            acc.actor_name = cfg.actor_name;
                        }
                        if acc.workspaces.is_empty() && !cfg.workspaces.is_empty() {
                            acc.workspaces = cfg.workspaces;
                            if acc.active_workspace_id.is_none() {
                                acc.active_workspace_id = cfg.active_workspace_id;
                            }
                        } else if acc.active_workspace_id.is_none() {
                            acc.active_workspace_id = cfg.active_workspace_id;
                        }
                        if acc.database_url.trim().is_empty() && !cfg.database_url.trim().is_empty()
                        {
                            acc.database_url = cfg.database_url;
                        }
                    }
                }
            }
        }
        merged
    }

    fn load_raw_from_path(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)?;
        let cfg: Self = toml::from_str(&raw)?;
        Ok(cfg)
    }

    fn write_raw_to_path(cfg: &Self, path: &Path) -> Result<()> {
        let toml_text = toml::to_string_pretty(cfg).map_err(|err| {
            CoreError::Io(std::io::Error::other(format!(
                "failed to serialize config.toml: {err}"
            )))
        })?;

        if let Some(parent) = path.parent() {
            ensure_private_dir(parent)?;
        }

        let seq = CONFIG_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.toml");
        let tmp_path = path.with_file_name(format!(".{file_name}.{pid}.{seq}.tmp"));

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let write_res = (|| -> std::io::Result<()> {
            let mut file = opts.open(&tmp_path)?;
            file.write_all(toml_text.as_bytes())?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(CoreError::Io(err));
        }

        if let Err(err) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(CoreError::Io(err));
        }
        Ok(())
    }

    /// Load connection configuration from a specific TOML file path (requires non-empty
    /// `database_url` or at least one configured workspace).
    pub fn load_from_path(path: &Path) -> Result<Self> {
        let mut cfg = Self::load_raw_from_path(path)?;
        let Some(url) = cfg.resolved_database_url() else {
            return Err(CoreError::ConfigMissing(format!(
                "`database_url` is empty in {}",
                path.display()
            )));
        };
        cfg.database_url = url;
        Ok(cfg)
    }

    /// Load connection configuration.
    ///
    /// Priority:
    /// 1. `DATABASE_URL` environment variable
    /// 2. `~/.config/teabloom/config.toml`
    /// 3. OS config directory (`teabloom/config.toml`)
    ///
    /// A higher-priority config file that stores only preferences (empty `database_url` and no
    /// `[[workspaces]]`) never shadows a valid connection in a lower-priority candidate; instead,
    /// loading falls back to the next candidate and merges saved optional preferences on top.
    pub fn load() -> Result<(Self, ConfigSource)> {
        Self::load_from_candidates(Self::env_database_url(), &Self::config_candidates())
    }

    /// Resolve connection configuration for an optional workspace selector (`id` or case-insensitive
    /// `name`).
    ///
    /// - When `selector` is `Some(sel)`, resolves strictly from saved `config.toml` workspaces
    ///   (bypassing `DATABASE_URL`) and returns a clear, credential-free error if not found.
    /// - When `selector` is `None`, preserves 100% of `TeabloomConfig::load()` priority.
    pub fn resolve_for_workspace(
        selector: Option<&str>,
    ) -> Result<(Self, ConfigSource, Option<WorkspaceProfile>)> {
        Self::resolve_for_workspace_from_candidates(
            selector,
            Self::env_database_url(),
            &Self::config_candidates(),
        )
    }

    pub fn resolve_for_workspace_from_candidates(
        selector: Option<&str>,
        env_database_url: Option<String>,
        candidates: &[PathBuf],
    ) -> Result<(Self, ConfigSource, Option<WorkspaceProfile>)> {
        if let Some(sel) = selector.map(str::trim).filter(|s| !s.is_empty()) {
            let saved_prefs = Self::load_preferences_from_candidates(candidates);
            for path in candidates {
                if !path.is_file() {
                    continue;
                }
                let mut cfg = Self::load_raw_from_path(path)?;
                if let Some(ws) = cfg.find_workspace(sel) {
                    let clean_url = validate_postgres_url(&ws.database_url)?;
                    cfg.database_url = clean_url;
                    cfg.active_workspace_id = Some(ws.id.clone());
                    if let Some(prefs) = &saved_prefs {
                        cfg.locale = prefs.locale.clone().or(cfg.locale);
                        cfg.theme = prefs.theme.clone().or(cfg.theme);
                        cfg.update_channel = prefs.update_channel.clone().or(cfg.update_channel);
                        cfg.auto_check_updates =
                            prefs.auto_check_updates.or(cfg.auto_check_updates);
                        cfg.last_update_check_at = prefs
                            .last_update_check_at
                            .clone()
                            .or(cfg.last_update_check_at);
                        cfg.welcome_dismissed = prefs.welcome_dismissed.or(cfg.welcome_dismissed);
                        cfg.onboarding_completed =
                            prefs.onboarding_completed.or(cfg.onboarding_completed);
                        cfg.actor_name = prefs.actor_name.clone().or(cfg.actor_name);
                    }
                    return Ok((cfg, ConfigSource::File(path.clone()), Some(ws)));
                }
            }
            let available: Vec<String> = saved_prefs
                .as_ref()
                .map(|p| {
                    p.effective_workspaces()
                        .into_iter()
                        .map(|w| format!("{} ({})", w.name, w.id))
                        .collect()
                })
                .unwrap_or_default();
            let detail = if available.is_empty() {
                format!("Workspace `{sel}` not found (no workspaces configured in config.toml)")
            } else {
                format!(
                    "Workspace `{sel}` not found. Available workspaces: {}",
                    available.join(", ")
                )
            };
            return Err(CoreError::ConfigMissing(detail));
        }

        let (cfg, source) = Self::load_from_candidates(env_database_url, candidates)?;
        let ws = match &source {
            ConfigSource::EnvVar => None,
            ConfigSource::File(_) => cfg.active_workspace(),
        };
        Ok((cfg, source, ws))
    }

    fn load_from_candidates(
        env_database_url: Option<String>,
        candidates: &[PathBuf],
    ) -> Result<(Self, ConfigSource)> {
        let saved_prefs = Self::load_preferences_from_candidates(candidates);
        let saved_locale = saved_prefs.as_ref().and_then(|c| c.locale.clone());
        let saved_theme = saved_prefs.as_ref().and_then(|c| c.theme.clone());
        let saved_channel = saved_prefs.as_ref().and_then(|c| c.update_channel.clone());
        let saved_auto_check = saved_prefs.as_ref().and_then(|c| c.auto_check_updates);
        let saved_last_check = saved_prefs
            .as_ref()
            .and_then(|c| c.last_update_check_at.clone());
        let saved_welcome_dismissed = saved_prefs.as_ref().and_then(|c| c.welcome_dismissed);
        let saved_onboarding_completed = saved_prefs.as_ref().and_then(|c| c.onboarding_completed);
        let saved_storage = saved_prefs.as_ref().and_then(|c| c.storage.clone());
        let saved_actor_name = saved_prefs.as_ref().and_then(|c| c.actor_name.clone());
        let saved_workspaces = saved_prefs
            .as_ref()
            .map(|c| c.workspaces.clone())
            .unwrap_or_default();
        let saved_active_ws = saved_prefs
            .as_ref()
            .and_then(|c| c.active_workspace_id.clone());
        let saved_enabled_plugins = saved_prefs
            .as_ref()
            .map(|c| normalize_enabled_plugins(&c.enabled_plugins))
            .unwrap_or_default();
        if let Some(trimmed) = env_database_url {
            return Ok((
                Self {
                    database_url: trimmed,
                    active_workspace_id: saved_active_ws,
                    actor_name: saved_actor_name,
                    workspaces: saved_workspaces,
                    locale: saved_locale,
                    theme: saved_theme,
                    update_channel: saved_channel,
                    auto_check_updates: saved_auto_check,
                    last_update_check_at: saved_last_check,
                    welcome_dismissed: saved_welcome_dismissed,
                    onboarding_completed: saved_onboarding_completed,
                    storage: saved_storage,
                    enabled_plugins: saved_enabled_plugins,
                },
                ConfigSource::EnvVar,
            ));
        }

        for path in candidates {
            if !path.is_file() {
                continue;
            }
            let mut cfg = Self::load_raw_from_path(path)?;
            let Some(resolved_url) = cfg.resolved_database_url() else {
                // Preference-only config file (e.g. written by auto-check updates or locale/theme
                // picker before DB setup): skip so fallback candidates with a real database_url
                // are still consulted.
                continue;
            };
            cfg.database_url = resolved_url;
            // Merge optional preferences from higher-priority candidates (e.g. default_config_path)
            // while preserving any fields from this file when unset in higher-priority files.
            cfg.locale = saved_locale.or(cfg.locale);
            cfg.theme = saved_theme.or(cfg.theme);
            cfg.update_channel = saved_channel.or(cfg.update_channel);
            cfg.auto_check_updates = saved_auto_check.or(cfg.auto_check_updates);
            cfg.last_update_check_at = saved_last_check.or(cfg.last_update_check_at);
            cfg.welcome_dismissed = saved_welcome_dismissed.or(cfg.welcome_dismissed);
            cfg.onboarding_completed = saved_onboarding_completed.or(cfg.onboarding_completed);
            cfg.storage = saved_storage.or(cfg.storage);
            cfg.actor_name = saved_actor_name.or(cfg.actor_name);
            if !saved_enabled_plugins.is_empty() {
                cfg.enabled_plugins = saved_enabled_plugins;
            } else {
                cfg.enabled_plugins = normalize_enabled_plugins(&cfg.enabled_plugins);
            }
            return Ok((cfg, ConfigSource::File(path.clone())));
        }

        let hint_path = Self::default_config_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "~/.config/teabloom/config.toml".to_string());

        Err(CoreError::ConfigMissing(format!(
            "Set DATABASE_URL or create {hint_path} with `database_url = \"postgres://...\"`"
        )))
    }
}

fn generate_workspace_id(name: &str, existing: &[WorkspaceProfile]) -> String {
    let mut base = String::new();
    let mut prev_dash = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            base.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !base.is_empty() {
            base.push('-');
            prev_dash = true;
        }
    }
    let base = base.trim_matches('-').to_string();
    let base = if base.is_empty() {
        "workspace".to_string()
    } else {
        base
    };
    if !existing.iter().any(|w| w.id == base) {
        return base;
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}-{suffix}");
        if !existing.iter().any(|w| w.id == candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

fn normalize_enabled_plugins(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for id in raw {
        let trimmed = id.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_save_and_load_round_trip() {
        let dir = std::env::temp_dir().join(format!(
            "teabloom-cfg-test-{}-{}",
            std::process::id(),
            CONFIG_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("config.toml");
        let cfg = TeabloomConfig {
            database_url: "  postgres://postgres:***@127.0.0.1:5432/teabloom  ".to_string(),
            locale: Some("zh-CN".to_string()),
            theme: Some("dark".to_string()),
            update_channel: Some("nightly".to_string()),
            auto_check_updates: Some(false),
            last_update_check_at: Some("2026-12-15T06:00:00Z".to_string()),
            ..Default::default()
        };
        cfg.save_to_path(&path).expect("save config");
        let loaded = TeabloomConfig::load_from_path(&path).expect("load config");
        assert_eq!(
            loaded.database_url,
            "postgres://postgres:***@127.0.0.1:5432/teabloom"
        );
        assert_eq!(loaded.locale.as_deref(), Some("zh-CN"));
        assert_eq!(loaded.theme.as_deref(), Some("dark"));
        assert_eq!(loaded.update_channel.as_deref(), Some("nightly"));
        assert_eq!(loaded.auto_check_updates, Some(false));
        assert_eq!(
            loaded.last_update_check_at.as_deref(),
            Some("2026-12-15T06:00:00Z")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_preferences_save_without_database_url_and_preserve_existing_fields() {
        let dir = std::env::temp_dir().join(format!(
            "teabloom-upd-prefs-test-{}-{}",
            std::process::id(),
            CONFIG_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("config.toml");

        TeabloomConfig::save_update_preferences_to_path(
            Some("nightly"),
            Some(false),
            Some("2026-12-15T06:00:00Z"),
            &path,
        )
        .expect("save update prefs without db");
        let raw = TeabloomConfig::load_raw_from_path(&path).expect("read raw");
        assert_eq!(raw.update_channel.as_deref(), Some("nightly"));
        assert_eq!(raw.auto_check_updates, Some(false));
        assert_eq!(
            raw.last_update_check_at.as_deref(),
            Some("2026-12-15T06:00:00Z")
        );
        assert!(raw.database_url.is_empty());

        // Partial update of only last_checked_at preserves channel and auto_check.
        TeabloomConfig::save_update_preferences_to_path(
            None,
            None,
            Some("2026-12-16T06:00:00Z"),
            &path,
        )
        .expect("update timestamp only");
        let raw2 = TeabloomConfig::load_raw_from_path(&path).expect("read raw2");
        assert_eq!(raw2.update_channel.as_deref(), Some("nightly"));
        assert_eq!(raw2.auto_check_updates, Some(false));
        assert_eq!(
            raw2.last_update_check_at.as_deref(),
            Some("2026-12-16T06:00:00Z")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn locale_preference_saves_without_database_url_and_preserves_existing_url() {
        let dir = std::env::temp_dir().join(format!(
            "teabloom-locale-test-{}-{}",
            std::process::id(),
            CONFIG_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("config.toml");

        // Demo mode: save locale even with no database_url yet.
        TeabloomConfig::save_locale_preference_to_path(Some("zh-CN"), &path)
            .expect("save locale without db");
        let raw = TeabloomConfig::load_raw_from_path(&path).expect("read raw");
        assert_eq!(raw.locale.as_deref(), Some("zh-CN"));
        assert!(raw.database_url.is_empty());
        // load_from_path still treats empty database_url as ConfigMissing.
        assert!(TeabloomConfig::load_from_path(&path).is_err());

        // Later saving a database URL preserves locale when merged; updating locale preserves URL.
        let cfg = TeabloomConfig {
            database_url: "postgres://localhost/teabloom".to_string(),
            locale: Some("zh-CN".to_string()),
            ..Default::default()
        };
        cfg.save_to_path(&path).expect("save db url");
        TeabloomConfig::save_locale_preference_to_path(Some("en"), &path)
            .expect("update locale");
        let loaded = TeabloomConfig::load_from_path(&path).expect("load full");
        assert_eq!(loaded.database_url, "postgres://localhost/teabloom");
        assert_eq!(loaded.locale.as_deref(), Some("en"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_falls_back_to_os_config_when_default_only_has_update_preferences() {
        let dir = std::env::temp_dir().join(format!(
            "teabloom-fallback-test-{}-{}",
            std::process::id(),
            CONFIG_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let default_path = dir.join("default").join("config.toml");
        let os_path = dir.join("os").join("config.toml");

        // User's DB connection lives in OS config dir (e.g. ~/Library/Application Support/teabloom/config.toml).
        let os_cfg = TeabloomConfig {
            database_url: "postgres://postgres:***@127.0.0.1:5432/teabloom".to_string(),
            locale: Some("zh-CN".to_string()),
            theme: Some("dark".to_string()),
            update_channel: Some("stable".to_string()),
            ..Default::default()
        };
        os_cfg.save_to_path(&os_path).expect("save os config");

        // Startup auto-check updates writes preference-only default config without database_url.
        TeabloomConfig::save_update_preferences_to_path(
            Some("nightly"),
            Some(false),
            Some("2026-12-15T14:00:00Z"),
            &default_path,
        )
        .expect("save preference-only default config");

        // Loading must skip preference-only default_path, fall back to os_path's database_url,
        // and merge higher-priority update preferences while preserving os_path's locale/theme.
        let candidates = vec![default_path.clone(), os_path.clone()];
        let (loaded, source) = TeabloomConfig::load_from_candidates(None, &candidates)
            .expect("should fall back to os config");
        assert!(matches!(source, ConfigSource::File(p) if p == os_path));
        assert_eq!(
            loaded.database_url,
            "postgres://postgres:***@127.0.0.1:5432/teabloom"
        );
        assert_eq!(loaded.locale.as_deref(), Some("zh-CN"));
        assert_eq!(loaded.theme.as_deref(), Some("dark"));
        assert_eq!(loaded.update_channel.as_deref(), Some("nightly"));
        assert_eq!(loaded.auto_check_updates, Some(false));
        assert_eq!(
            loaded.last_update_check_at.as_deref(),
            Some("2026-12-15T14:00:00Z")
        );

        // Standalone preferences load also merges across both files.
        let prefs = TeabloomConfig::load_preferences_from_candidates(&candidates)
            .expect("merged preferences");
        assert_eq!(prefs.locale.as_deref(), Some("zh-CN"));
        assert_eq!(prefs.theme.as_deref(), Some("dark"));
        assert_eq!(prefs.update_channel.as_deref(), Some("nightly"));
        assert_eq!(prefs.auto_check_updates, Some(false));
        assert_eq!(
            prefs.last_update_check_at.as_deref(),
            Some("2026-12-15T14:00:00Z")
        );

        // If every existing candidate lacks database_url, load must still return ConfigMissing.
        let missing = TeabloomConfig::load_from_candidates(None, &[default_path]);
        assert!(matches!(missing, Err(CoreError::ConfigMissing(_))));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_validation_accepts_postgres_and_sqlite_and_rejects_invalid() {
        assert!(
            TeabloomConfig {
                database_url: "   ".to_string(),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            TeabloomConfig {
                database_url: "mysql://localhost/db".to_string(),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            TeabloomConfig {
                database_url: "postgresql://localhost/teabloom".to_string(),
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
        assert_eq!(
            TeabloomConfig {
                database_url: "  sqlite::memory:  ".to_string(),
                ..Default::default()
            }
            .validate()
            .unwrap(),
            "sqlite::memory:"
        );

        let dir = std::env::temp_dir().join(format!(
            "teabloom-sqlite-val-{}-{}",
            std::process::id(),
            CONFIG_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let db_file = dir.join("workspace.db");
        let url = TeabloomConfig::sqlite_url_for_path(&db_file);
        assert!(TeabloomConfig::is_sqlite_url(&url));
        assert!(!TeabloomConfig::is_postgres_url(&url));
        assert_eq!(
            TeabloomConfig {
                database_url: url.clone(),
                ..Default::default()
            }
            .validate()
            .unwrap(),
            url
        );
        assert_eq!(TeabloomConfig::sqlite_display_name(&url), "workspace.db");

        // Reject empty path, trailing slash, bare ~, and existing directory path.
        for bad in [
            "sqlite://",
            "sqlite://   ",
            "sqlite:///tmp/",
            "sqlite://~",
            "sqlite://~/",
            &format!("sqlite://{}", dir.display()),
        ] {
            assert!(
                TeabloomConfig {
                    database_url: bad.to_string(),
                    ..Default::default()
                }
                .validate()
                .is_err(),
                "expected `{bad}` to be rejected"
            );
        }

        // `~/` expands against home_dir.
        if let Some(home) = dirs::home_dir() {
            let expanded = TeabloomConfig {
                database_url: "sqlite://~/teabloom-test/local.db".to_string(),
                ..Default::default()
            }
            .validate()
            .expect("tilde path should expand");
            let expected =
                TeabloomConfig::sqlite_url_for_path(&home.join("teabloom-test/local.db"));
            assert_eq!(expanded, expected);
        }

        assert!(TeabloomConfig::default_sqlite_path().is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn welcome_and_onboarding_flags_persist_without_database_url_and_merge() {
        let dir = std::env::temp_dir().join(format!(
            "teabloom-welcome-test-{}-{}",
            std::process::id(),
            CONFIG_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("config.toml");

        TeabloomConfig::save_welcome_dismissed_to_path(true, &path)
            .expect("save welcome_dismissed without db");
        TeabloomConfig::save_onboarding_completed_to_path(true, &path)
            .expect("save onboarding_completed without db");

        let raw = TeabloomConfig::load_raw_from_path(&path).expect("read raw");
        assert!(raw.database_url.is_empty());
        assert_eq!(raw.welcome_dismissed, Some(true));
        assert_eq!(raw.onboarding_completed, Some(true));

        // Saving a database_url later preserves welcome/onboarding flags when merged via candidates.
        let os_path = dir.join("os").join("config.toml");
        let os_cfg = TeabloomConfig {
            database_url: "postgres://localhost/teabloom".to_string(),
            ..Default::default()
        };
        os_cfg.save_to_path(&os_path).expect("save os config");

        let (loaded, _src) = TeabloomConfig::load_from_candidates(None, &[path.clone(), os_path])
            .expect("load merged");
        assert_eq!(loaded.database_url, "postgres://localhost/teabloom");
        assert_eq!(loaded.welcome_dismissed, Some(true));
        assert_eq!(loaded.onboarding_completed, Some(true));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn storage_config_saves_clears_preserves_other_fields_and_sets_0600() {
        let dir = std::env::temp_dir().join(format!(
            "teabloom-storage-cfg-test-{}-{}",
            std::process::id(),
            CONFIG_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("config.toml");

        let base = TeabloomConfig {
            database_url: "postgres://localhost/teabloom".to_string(),
            locale: Some("zh-CN".to_string()),
            theme: Some("dark".to_string()),
            ..Default::default()
        };
        base.save_to_path(&path).expect("save base");

        let storage = StorageConfig {
            endpoint: "http://127.0.0.1:9000/".to_string(),
            region: "us-east-1".to_string(),
            bucket: "teabloom-files".to_string(),
            prefix: Some("/org-a/".to_string()),
            access_key_id: "minio-ak".to_string(),
            secret_access_key: "minio-sk".to_string(),
            path_style: true,
        };
        TeabloomConfig::save_storage_config_to_path(&storage, &path).expect("save storage");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = TeabloomConfig::load_from_path(&path).expect("reload");
        assert_eq!(loaded.database_url, "postgres://localhost/teabloom");
        assert_eq!(loaded.locale.as_deref(), Some("zh-CN"));
        let s = loaded.storage.expect("storage present");
        assert_eq!(s.endpoint, "http://127.0.0.1:9000");
        assert_eq!(s.prefix.as_deref(), Some("org-a"));
        assert_eq!(s.bucket, "teabloom-files");

        TeabloomConfig::clear_storage_config_to_path(&path).expect("clear storage");
        let after_clear = TeabloomConfig::load_from_path(&path).expect("reload after clear");
        assert!(after_clear.storage.is_none());
        assert_eq!(after_clear.database_url, "postgres://localhost/teabloom");
        assert_eq!(after_clear.locale.as_deref(), Some("zh-CN"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_single_database_url_upgrades_losslessly_and_supports_workspace_crud() {
        let dir = std::env::temp_dir().join(format!(
            "teabloom-ws-crud-{}-{}",
            std::process::id(),
            CONFIG_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("config.toml");

        // 1. Legacy single-URL config.toml with existing preferences.
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            &path,
            r#"
database_url = "postgres://alice:secret123@127.0.0.1:5432/legacy_db"
locale = "zh-CN"
theme = "dark"
update_channel = "nightly"
welcome_dismissed = true
onboarding_completed = true
"#,
        )
        .unwrap();

        let mut cfg = TeabloomConfig::load_from_path(&path).expect("load legacy config");
        let effective = cfg.effective_workspaces();
        assert_eq!(effective.len(), 1);
        assert_eq!(effective[0].id, "default");
        assert_eq!(effective[0].name, "Default");
        assert_eq!(effective[0].kind, WorkspaceKind::Postgres);
        assert_eq!(
            effective[0].database_url,
            "postgres://alice:secret123@127.0.0.1:5432/legacy_db"
        );

        // 2. Adding a second workspace migrates the legacy workspace without losing it.
        let prod = cfg
            .upsert_workspace(
                None,
                "Production Ops",
                "postgresql://ops:pw@db.internal:5432/prod",
                Some("Alice"),
                true,
            )
            .expect("create prod workspace");
        assert_eq!(prod.id, "production-ops");
        assert_eq!(cfg.workspaces.len(), 2);
        assert_eq!(cfg.active_workspace_id.as_deref(), Some("production-ops"));
        assert_eq!(cfg.database_url, "postgresql://ops:pw@db.internal:5432/prod");

        // Duplicate name (case-insensitive) and invalid URL must be rejected.
        assert!(
            cfg.upsert_workspace(
                None,
                "production ops",
                "postgres://localhost/other",
                None,
                false
            )
            .is_err()
        );
        assert!(
            cfg.upsert_workspace(None, "Staging", "mysql://localhost/staging", None, false)
                .is_err()
        );
        assert!(
            cfg.upsert_workspace(None, "   ", "postgres://localhost/staging", None, false)
                .is_err()
        );

        // 3. Atomic 0600 save preserves all unrelated preferences.
        cfg.actor_name = Some("GlobalOperator".to_string());
        cfg.save_workspace_state_to_path(&path)
            .expect("save workspace state");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let reloaded = TeabloomConfig::load_from_path(&path).expect("reload upgraded config");
        assert_eq!(reloaded.workspaces.len(), 2);
        assert_eq!(
            reloaded.active_workspace_id.as_deref(),
            Some("production-ops")
        );
        assert_eq!(reloaded.locale.as_deref(), Some("zh-CN"));
        assert_eq!(reloaded.theme.as_deref(), Some("dark"));
        assert_eq!(reloaded.update_channel.as_deref(), Some("nightly"));
        assert_eq!(reloaded.welcome_dismissed, Some(true));
        assert_eq!(reloaded.onboarding_completed, Some(true));
        assert_eq!(reloaded.actor_name.as_deref(), Some("GlobalOperator"));
        assert_eq!(
            reloaded.effective_actor_name(Some("production-ops")).as_deref(),
            Some("Alice")
        );
        assert_eq!(
            reloaded.effective_actor_name(Some("default")).as_deref(),
            Some("GlobalOperator")
        );

        // 4. Edit existing workspace (rename + clear per-workspace actor).
        let mut editable = reloaded;
        let updated = editable
            .upsert_workspace(
                Some("production-ops"),
                "Prod Primary",
                "postgresql://ops:newpw@db.internal:5432/prod2",
                None,
                false,
            )
            .expect("edit prod workspace");
        assert_eq!(updated.name, "Prod Primary");
        assert_eq!(updated.actor_name, None);

        // 5. Deleting active workspace promotes next remaining workspace.
        let next_active = editable
            .delete_workspace("production-ops")
            .expect("delete active")
            .expect("fallback active");
        assert_eq!(next_active.id, "default");
        assert_eq!(editable.active_workspace_id.as_deref(), Some("default"));
        assert_eq!(
            editable.database_url,
            "postgres://alice:secret123@127.0.0.1:5432/legacy_db"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_for_workspace_matches_by_id_or_name_and_errors_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "teabloom-ws-resolve-{}-{}",
            std::process::id(),
            CONFIG_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("config.toml");

        let mut cfg = TeabloomConfig {
            actor_name: Some("DefaultBot".to_string()),
            ..Default::default()
        };
        cfg.upsert_workspace(
            None,
            "Personal",
            "postgres://u:pw1@127.0.0.1:5432/personal",
            None,
            true,
        )
        .unwrap();
        cfg.upsert_workspace(
            None,
            "Warehouse",
            "postgres://u:pw2@127.0.0.1:5432/warehouse",
            Some("OpsAgent"),
            false,
        )
        .unwrap();
        cfg.save_workspace_state_to_path(&path).unwrap();

        let candidates = vec![path.clone()];

        // Explicit workspace selector bypasses DATABASE_URL env var and resolves by name (case-insensitive).
        let (resolved, _src, ws) = TeabloomConfig::resolve_for_workspace_from_candidates(
            Some("WAREHOUSE"),
            Some("postgres://env:pw@127.0.0.1:5432/env_db".to_string()),
            &candidates,
        )
        .expect("resolve by name");
        assert_eq!(
            resolved.database_url,
            "postgres://u:pw2@127.0.0.1:5432/warehouse"
        );
        assert_eq!(ws.as_ref().map(|w| w.id.as_str()), Some("warehouse"));
        assert_eq!(
            resolved.effective_actor_name(Some("warehouse")).as_deref(),
            Some("OpsAgent")
        );

        // Without selector, DATABASE_URL env var still wins (100% backward compatible).
        let (env_cfg, env_src, env_ws) = TeabloomConfig::resolve_for_workspace_from_candidates(
            None,
            Some("postgres://env:pw@127.0.0.1:5432/env_db".to_string()),
            &candidates,
        )
        .expect("resolve via env");
        assert!(matches!(env_src, ConfigSource::EnvVar));
        assert!(env_ws.is_none());
        assert_eq!(
            env_cfg.database_url,
            "postgres://env:pw@127.0.0.1:5432/env_db"
        );

        // Unknown workspace returns a clear error listing available names without leaking passwords.
        let err = TeabloomConfig::resolve_for_workspace_from_candidates(
            Some("nonexistent"),
            None,
            &candidates,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("nonexistent"));
        assert!(msg.contains("Warehouse"));
        assert!(!msg.contains("pw1"));
        assert!(!msg.contains("pw2"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn url_redaction_and_display_target_never_leak_passwords() {
        let raw = "postgres://admin:super_secret_pw@db.example.com:5432/teabloom?sslmode=require";
        let redacted = redact_database_url(raw);
        assert!(!redacted.contains("super_secret_pw"));
        assert!(redacted.contains("db.example.com:5432/teabloom"));

        let target = display_database_target(raw);
        assert_eq!(target, "db.example.com:5432/teabloom");
        assert!(!target.contains("admin"));
        assert!(!target.contains("super_secret_pw"));

        let fallback = redact_database_url("postgres://admin:my secret@host:5432/db");
        assert!(!fallback.contains("my secret"));
        assert!(fallback.contains("***"));
    }

    #[test]
    fn audit_context_with_actor_name_formats_and_falls_back() {
        let with_name = crate::model::AuditContext::desktop_with_actor(Some("  Finley  "));
        assert_eq!(with_name.detail.as_deref(), Some("Finley (desktop)"));
        let blank = crate::model::AuditContext::desktop_with_actor(Some("   "));
        assert_eq!(blank.detail.as_deref(), Some("teabloom-app"));
        let none = crate::model::AuditContext::desktop_with_actor(None);
        assert_eq!(none.detail.as_deref(), Some("teabloom-app"));

        let mcp_named = crate::model::AuditContext::mcp_with_actor(Some("Agent-A"));
        assert_eq!(mcp_named.detail.as_deref(), Some("Agent-A (mcp)"));
        let mcp_default = crate::model::AuditContext::mcp_with_actor(None);
        assert_eq!(mcp_default.detail.as_deref(), Some("teabloom-mcp"));
    }

    #[test]
    fn enabled_plugins_round_trip_and_plugins_dir_resolution() {
        let dir = std::env::temp_dir().join(format!(
            "teabloom-plugins-cfg-test-{}-{}",
            std::process::id(),
            CONFIG_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("config.toml");

        let base = TeabloomConfig {
            database_url: "postgres://localhost/teabloom".to_string(),
            locale: Some("en".to_string()),
            ..Default::default()
        };
        base.save_to_path(&path).expect("save base");

        TeabloomConfig::save_enabled_plugins_to_path(
            &[
                " com.teabloom.row-inspector ".to_string(),
                "".to_string(),
                "com.teabloom.row-inspector".to_string(),
                "com.example.other".to_string(),
            ],
            &path,
        )
        .expect("save enabled plugins");

        let loaded = TeabloomConfig::load_from_path(&path).expect("reload");
        assert_eq!(
            loaded.enabled_plugins,
            vec![
                "com.teabloom.row-inspector".to_string(),
                "com.example.other".to_string()
            ]
        );
        assert_eq!(loaded.database_url, "postgres://localhost/teabloom");
        assert_eq!(loaded.locale.as_deref(), Some("en"));

        // Clearing back to empty omits the field and preserves other settings.
        TeabloomConfig::save_enabled_plugins_to_path(&[], &path).expect("clear enabled plugins");
        let after_clear = TeabloomConfig::load_from_path(&path).expect("reload after clear");
        assert!(after_clear.enabled_plugins.is_empty());
        assert_eq!(after_clear.locale.as_deref(), Some("en"));

        let home = PathBuf::from("/tmp/fake-home");
        assert_eq!(
            TeabloomConfig::resolve_plugins_dir(None, Some(&home)),
            Some(home.join(".config").join("teabloom").join("plugins"))
        );
        assert_eq!(
            TeabloomConfig::resolve_plugins_dir(Some("~/my-plugins"), Some(&home)),
            Some(home.join("my-plugins"))
        );
        assert_eq!(
            TeabloomConfig::resolve_plugins_dir(Some("  /opt/tb-plugins  "), Some(&home)),
            Some(PathBuf::from("/opt/tb-plugins"))
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
