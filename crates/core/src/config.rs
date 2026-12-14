use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};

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

    /// Validate that `database_url` is a non-empty PostgreSQL connection string.
    pub fn validate(&self) -> Result<String> {
        let trimmed = self.database_url.trim();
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

    /// Atomically persist this config (requiring a valid `database_url`) to
    /// `~/.config/teabloom/config.toml` with restrictive permissions (`0600` on Unix).
    /// Preserves an existing `locale` preference if `self.locale` is `None`.
    pub fn save_to_default_path(&self) -> Result<PathBuf> {
        let path = Self::default_config_path().ok_or_else(|| {
            CoreError::ConfigMissing("Could not determine user home directory".to_string())
        })?;
        let mut merged = self.clone();
        if (merged.locale.is_none() || merged.theme.is_none())
            && let Ok(existing) = Self::load_raw_from_path(&path)
        {
            if merged.locale.is_none() {
                merged.locale = existing.locale;
            }
            if merged.theme.is_none() {
                merged.theme = existing.theme;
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

    /// Load raw preferences from the config file (ignoring `DATABASE_URL` env var and allowing an
    /// empty `database_url`).
    pub fn load_preferences() -> Option<Self> {
        let candidates: Vec<PathBuf> = [Self::default_config_path(), Self::os_config_path()]
            .into_iter()
            .flatten()
            .collect();
        for path in &candidates {
            if path.is_file()
                && let Ok(cfg) = Self::load_raw_from_path(path)
            {
                return Some(cfg);
            }
        }
        None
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
    pub fn load() -> Result<(Self, ConfigSource)> {
        let saved_locale = Self::load_locale_preference();
        let saved_theme = Self::load_theme_preference();
        if let Some(trimmed) = Self::env_database_url() {
            return Ok((
                Self {
                    database_url: trimmed,
                    locale: saved_locale,
                    theme: saved_theme,
                },
                ConfigSource::EnvVar,
            ));
        }

        let candidates: Vec<PathBuf> = [Self::default_config_path(), Self::os_config_path()]
            .into_iter()
            .flatten()
            .collect();

        for path in &candidates {
            if path.is_file() {
                let cfg = Self::load_from_path(path)?;
                return Ok((cfg, ConfigSource::File(path.clone())));
            }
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
            database_url: "  postgres://postgres:secret@127.0.0.1:5432/teabloom  ".to_string(),
            locale: Some("zh-CN".to_string()),
            theme: Some("dark".to_string()),
        };
        cfg.save_to_path(&path).expect("save config");
        let loaded = TeabloomConfig::load_from_path(&path).expect("load config");
        assert_eq!(
            loaded.database_url,
            "postgres://postgres:secret@127.0.0.1:5432/teabloom"
        );
        assert_eq!(loaded.locale.as_deref(), Some("zh-CN"));
        assert_eq!(loaded.theme.as_deref(), Some("dark"));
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
            theme: None,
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
    fn config_validation_rejects_empty_and_non_postgres_urls() {
        assert!(
            TeabloomConfig {
                database_url: "   ".to_string(),
                locale: None,
                theme: None,
            }
            .validate()
            .is_err()
        );
        assert!(
            TeabloomConfig {
                database_url: "mysql://localhost/db".to_string(),
                locale: None,
                theme: None,
            }
            .validate()
            .is_err()
        );
        assert!(
            TeabloomConfig {
                database_url: "postgresql://localhost/teabloom".to_string(),
                locale: None,
                theme: None,
            }
            .validate()
            .is_ok()
        );
    }
}
