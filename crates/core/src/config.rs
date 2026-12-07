use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};

static CONFIG_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeabloomConfig {
    pub database_url: String,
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

    /// Atomically persist this config to `~/.config/teabloom/config.toml` with restrictive
    /// permissions (`0600` on Unix) so database credentials are protected.
    pub fn save_to_default_path(&self) -> Result<PathBuf> {
        let path = Self::default_config_path().ok_or_else(|| {
            CoreError::ConfigMissing("Could not determine user home directory".to_string())
        })?;
        self.save_to_path(&path)?;
        Ok(path)
    }

    /// Atomically persist this config to an explicit path.
    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        let clean_url = self.validate()?;
        let normalized = Self {
            database_url: clean_url,
        };
        let toml_text = toml::to_string_pretty(&normalized).map_err(|err| {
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

    /// Load connection configuration from a specific TOML file path.
    pub fn load_from_path(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)?;
        let cfg: Self = toml::from_str(&raw)?;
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
        if let Some(trimmed) = Self::env_database_url() {
            return Ok((
                Self {
                    database_url: trimmed,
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
        };
        cfg.save_to_path(&path).expect("save config");
        let loaded = TeabloomConfig::load_from_path(&path).expect("load config");
        assert_eq!(
            loaded.database_url,
            "postgres://postgres:secret@127.0.0.1:5432/teabloom"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_validation_rejects_empty_and_non_postgres_urls() {
        assert!(
            TeabloomConfig {
                database_url: "   ".to_string()
            }
            .validate()
            .is_err()
        );
        assert!(
            TeabloomConfig {
                database_url: "mysql://localhost/db".to_string()
            }
            .validate()
            .is_err()
        );
        assert!(
            TeabloomConfig {
                database_url: "postgresql://localhost/teabloom".to_string()
            }
            .validate()
            .is_ok()
        );
    }
}
