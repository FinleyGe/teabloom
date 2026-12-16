use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::storage::StorageConfig;

static CONFIG_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeabloomConfig {
    #[serde(default)]
    pub database_url: String,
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

    /// Validate that `database_url` is a supported PostgreSQL or SQLite connection string.
    pub fn validate(&self) -> Result<String> {
        let trimmed = self.database_url.trim();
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

    /// Atomically persist this config (requiring a valid `database_url`) to
    /// `~/.config/teabloom/config.toml` with restrictive permissions (`0600` on Unix).
    /// Preserves existing optional preferences (`locale`, `theme`, updater settings) when `None`.
    pub fn save_to_default_path(&self) -> Result<PathBuf> {
        let path = Self::default_config_path().ok_or_else(|| {
            CoreError::ConfigMissing("Could not determine user home directory".to_string())
        })?;
        let mut merged = self.clone();
        if (merged.locale.is_none()
            || merged.theme.is_none()
            || merged.update_channel.is_none()
            || merged.auto_check_updates.is_none()
            || merged.last_update_check_at.is_none()
            || merged.welcome_dismissed.is_none()
            || merged.onboarding_completed.is_none()
            || merged.storage.is_none())
            && let Some(existing) = Self::load_preferences()
        {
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
        }
        merged.save_to_path(&path)?;
        Ok(path)
    }

    /// Atomically persist this config (requiring a valid `database_url`) to an explicit path.
    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        let clean_url = self.validate()?;
        let normalized = Self {
            database_url: clean_url,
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
        };
        Self::write_raw_to_path(&normalized, path)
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
    /// `database_url`).
    pub fn load_from_path(path: &Path) -> Result<Self> {
        let cfg = Self::load_raw_from_path(path)?;
        if cfg.database_url.trim().is_empty() {
            return Err(CoreError::ConfigMissing(format!(
                "`database_url` is empty in {}",
                path.display()
            )));
        }
        Ok(cfg)
    }

    /// Load connection configuration.
    ///
    /// Priority:
    /// 1. `DATABASE_URL` environment variable
    /// 2. `~/.config/teabloom/config.toml`
    /// 3. OS config directory (`teabloom/config.toml`)
    ///
    /// A higher-priority config file that stores only preferences (empty `database_url`) never
    /// shadows a valid `database_url` in a lower-priority candidate; instead, loading falls back
    /// to the next candidate and merges saved optional preferences on top.
    pub fn load() -> Result<(Self, ConfigSource)> {
        Self::load_from_candidates(Self::env_database_url(), &Self::config_candidates())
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
        if let Some(trimmed) = env_database_url {
            return Ok((
                Self {
                    database_url: trimmed,
                    locale: saved_locale,
                    theme: saved_theme,
                    update_channel: saved_channel,
                    auto_check_updates: saved_auto_check,
                    last_update_check_at: saved_last_check,
                    welcome_dismissed: saved_welcome_dismissed,
                    onboarding_completed: saved_onboarding_completed,
                    storage: saved_storage,
                },
                ConfigSource::EnvVar,
            ));
        }

        for path in candidates {
            if !path.is_file() {
                continue;
            }
            let mut cfg = Self::load_raw_from_path(path)?;
            if cfg.database_url.trim().is_empty() {
                // Preference-only config file (e.g. written by auto-check updates or locale/theme
                // picker before DB setup): skip so fallback candidates with a real database_url
                // are still consulted.
                continue;
            }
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
            welcome_dismissed: None,
            onboarding_completed: None,
            storage: None,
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
            auto_check_updates: None,
            last_update_check_at: None,
            welcome_dismissed: None,
            onboarding_completed: None,
            storage: None,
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
}
