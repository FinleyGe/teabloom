use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::config::TeabloomConfig;
use crate::ident::validate_table_name;
use crate::model::{RowData, TableSchema, TableSummary};
use crate::tree::TableSnapshot;

/// On-disk schema version for Teabloom's Stale-While-Revalidate (SWR) local cache.
/// Bump this whenever the serialized layout changes incompatibly so stale files fail soft.
pub const CACHE_SCHEMA_VERSION: u32 = 1;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Compute a credential-safe, fixed-length SHA-256 hex namespace key for a PostgreSQL connection URL.
/// Never include raw URLs, hostnames, usernames, or passwords in cache directory paths or payloads.
pub fn cache_key_for_database_url(database_url: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(database_url.trim().as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn is_valid_cache_key(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedManifest {
    pub version: u32,
    pub updated_at: DateTime<Utc>,
    pub tables: Vec<TableSummary>,
    pub last_active_table: Option<String>,
    pub saved_layout: Option<serde_json::Value>,
}

impl CachedManifest {
    pub fn new(
        tables: Vec<TableSummary>,
        last_active_table: Option<String>,
        saved_layout: Option<serde_json::Value>,
    ) -> Self {
        Self {
            version: CACHE_SCHEMA_VERSION,
            updated_at: Utc::now(),
            tables,
            last_active_table,
            saved_layout,
        }
    }
}

/// Raw, unevaluated table payload persisted for instant cold-start hydration.
/// Formula values (`computed`) and `TreeIndex` are intentionally omitted and rebuilt in memory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedTableSnapshot {
    pub version: u32,
    pub updated_at: DateTime<Utc>,
    pub schema: TableSchema,
    pub rows: Vec<RowData>,
}

impl CachedTableSnapshot {
    pub fn new(schema: TableSchema, rows: Vec<RowData>) -> Self {
        Self {
            version: CACHE_SCHEMA_VERSION,
            updated_at: Utc::now(),
            schema,
            rows,
        }
    }

    pub fn into_snapshot(self) -> TableSnapshot {
        TableSnapshot::new(self.schema, self.rows)
    }
}

/// Credential-safe, atomic local disk cache backing Stale-While-Revalidate cold starts.
///
/// Layout on disk:
/// ```text
/// <root>/v1/<sha256_hex(database_url)>/
///   manifest.json
///   tables/<validated_table_name>.json
/// ```
#[derive(Debug, Clone)]
pub struct DiskCache {
    root: PathBuf,
}

impl DiskCache {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn default_location() -> Option<Self> {
        TeabloomConfig::default_cache_dir().map(Self::new)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn namespace_dir(&self, cache_key: &str) -> Option<PathBuf> {
        if !is_valid_cache_key(cache_key) {
            return None;
        }
        Some(
            self.root
                .join(format!("v{CACHE_SCHEMA_VERSION}"))
                .join(cache_key),
        )
    }

    fn manifest_path(&self, cache_key: &str) -> Option<PathBuf> {
        Some(self.namespace_dir(cache_key)?.join("manifest.json"))
    }

    fn tables_dir(&self, cache_key: &str) -> Option<PathBuf> {
        Some(self.namespace_dir(cache_key)?.join("tables"))
    }

    fn table_path(&self, cache_key: &str, table_name: &str) -> Option<PathBuf> {
        if validate_table_name(table_name).is_err() {
            return None;
        }
        Some(self.tables_dir(cache_key)?.join(format!("{table_name}.json")))
    }

    /// Load the cached workspace manifest for `cache_key`.
    /// Fails soft (`None`) if missing, corrupt, unreadable, or schema-version mismatched.
    pub fn load_manifest(&self, cache_key: &str) -> Option<CachedManifest> {
        let path = self.manifest_path(cache_key)?;
        let bytes = fs::read(&path).ok()?;
        let manifest: CachedManifest = serde_json::from_slice(&bytes).ok()?;
        if manifest.version != CACHE_SCHEMA_VERSION {
            return None;
        }
        Some(manifest)
    }

    /// Atomically persist the workspace manifest for `cache_key`.
    pub fn save_manifest(
        &self,
        cache_key: &str,
        manifest: &CachedManifest,
    ) -> std::io::Result<()> {
        let Some(ns_dir) = self.namespace_dir(cache_key) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid cache_key",
            ));
        };
        ensure_private_dir(&self.root)?;
        ensure_private_dir(&self.root.join(format!("v{CACHE_SCHEMA_VERSION}")))?;
        ensure_private_dir(&ns_dir)?;

        let path = ns_dir.join("manifest.json");
        let bytes = serde_json::to_vec(manifest).map_err(std::io::Error::other)?;
        atomic_write_private(&path, &bytes)
    }

    /// Load a cached raw table snapshot for `(cache_key, table_name)`.
    /// Fails soft (`None`) on invalid table name, missing file, corrupt JSON, or version/name mismatch.
    pub fn load_table(&self, cache_key: &str, table_name: &str) -> Option<CachedTableSnapshot> {
        let path = self.table_path(cache_key, table_name)?;
        let bytes = fs::read(&path).ok()?;
        let cached: CachedTableSnapshot = serde_json::from_slice(&bytes).ok()?;
        if cached.version != CACHE_SCHEMA_VERSION || cached.schema.name != table_name {
            return None;
        }
        Some(cached)
    }

    /// Atomically persist raw `(schema, rows)` for a table.
    pub fn save_raw_table(
        &self,
        cache_key: &str,
        schema: &TableSchema,
        rows: &[RowData],
    ) -> std::io::Result<()> {
        if validate_table_name(&schema.name).is_err() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid table name for cache",
            ));
        }
        let Some(ns_dir) = self.namespace_dir(cache_key) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid cache_key",
            ));
        };
        let tables_dir = ns_dir.join("tables");
        ensure_private_dir(&self.root)?;
        ensure_private_dir(&self.root.join(format!("v{CACHE_SCHEMA_VERSION}")))?;
        ensure_private_dir(&ns_dir)?;
        ensure_private_dir(&tables_dir)?;

        let payload = CachedTableSnapshot::new(schema.clone(), rows.to_vec());
        let bytes = serde_json::to_vec(&payload).map_err(std::io::Error::other)?;
        let path = tables_dir.join(format!("{}.json", schema.name));
        atomic_write_private(&path, &bytes)
    }

    /// Convenience wrapper to persist a `TableSnapshot`'s raw schema and rows.
    pub fn save_table(&self, cache_key: &str, snapshot: &TableSnapshot) -> std::io::Result<()> {
        let rows: Vec<RowData> = snapshot.rows.values().cloned().collect();
        self.save_raw_table(cache_key, &snapshot.schema, &rows)
    }

    /// Remove a cached table file if it exists (no error if already absent).
    pub fn remove_table(&self, cache_key: &str, table_name: &str) -> std::io::Result<()> {
        let Some(path) = self.table_path(cache_key, table_name) else {
            return Ok(());
        };
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Remove the entire cached namespace directory for `cache_key` (manifest + all tables).
    pub fn clear_namespace(&self, cache_key: &str) -> std::io::Result<()> {
        let Some(ns_dir) = self.namespace_dir(cache_key) else {
            return Ok(());
        };
        match fs::remove_dir_all(ns_dir) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }
}

fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn atomic_write_private(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = target.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "target has no parent dir")
    })?;
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("cache");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }

    let write_res = (|| -> std::io::Result<()> {
        let mut file = opts.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seed::{build_sample_inventory_snapshot, build_sample_todos_snapshot};

    fn unique_temp_cache(label: &str) -> (PathBuf, DiskCache) {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "teabloom_cache_test_{label}_{}_{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let cache = DiskCache::new(dir.clone());
        (dir, cache)
    }

    #[test]
    fn cache_key_is_sha256_hex_and_hides_credentials() {
        let url = "postgres://secret_user:super_secret_pw@db.internal.example:5432/prod_db";
        let key = cache_key_for_database_url(url);
        assert_eq!(key.len(), 64);
        assert!(is_valid_cache_key(&key));
        assert!(!key.contains("secret_user"));
        assert!(!key.contains("super_secret_pw"));
        assert!(!key.contains("db.internal.example"));
        assert!(!key.contains("prod_db"));
        // Deterministic & trims outer whitespace.
        assert_eq!(key, cache_key_for_database_url(&format!("  {url}\n")));
    }

    #[test]
    fn manifest_and_table_round_trip_and_atomic_overwrite() {
        let (dir, cache) = unique_temp_cache("roundtrip");
        let url = "postgres://alice:hunter2@10.0.0.42:5432/mydb";
        let key = cache_key_for_database_url(url);

        let todos = build_sample_todos_snapshot();
        let inv = build_sample_inventory_snapshot();

        let manifest = CachedManifest::new(
            vec![
                TableSummary {
                    id: 1,
                    name: "todos".to_string(),
                    display_name: "Tasks".to_string(),
                    tree_enabled: true,
                    primary_col_id: todos.schema.primary_col_id,
                    row_count: todos.total_rows() as i64,
                },
                TableSummary {
                    id: 2,
                    name: "inventory".to_string(),
                    display_name: "Inventory".to_string(),
                    tree_enabled: true,
                    primary_col_id: inv.schema.primary_col_id,
                    row_count: inv.total_rows() as i64,
                },
            ],
            Some("inventory".to_string()),
            Some(serde_json::json!({"dock": "v1"})),
        );

        cache.save_manifest(&key, &manifest).unwrap();
        cache.save_table(&key, &todos).unwrap();
        cache.save_table(&key, &inv).unwrap();

        let loaded_manifest = cache.load_manifest(&key).expect("manifest exists");
        assert_eq!(loaded_manifest.tables.len(), 2);
        assert_eq!(
            loaded_manifest.last_active_table.as_deref(),
            Some("inventory")
        );
        assert_eq!(
            loaded_manifest.saved_layout,
            Some(serde_json::json!({"dock": "v1"}))
        );

        let loaded_todos = cache.load_table(&key, "todos").expect("todos exists");
        assert_eq!(loaded_todos.schema.name, "todos");
        assert_eq!(loaded_todos.rows.len(), todos.total_rows());
        let rebuilt = loaded_todos.into_snapshot();
        assert_eq!(rebuilt.total_rows(), todos.total_rows());

        // Atomic overwrite works cleanly.
        let mut updated_manifest = loaded_manifest.clone();
        updated_manifest.last_active_table = Some("todos".to_string());
        cache.save_manifest(&key, &updated_manifest).unwrap();
        assert_eq!(
            cache
                .load_manifest(&key)
                .unwrap()
                .last_active_table
                .as_deref(),
            Some("todos")
        );

        // Verify no credentials or URL substrings appear in any path or file contents.
        let manifest_bytes = fs::read_to_string(cache.manifest_path(&key).unwrap()).unwrap();
        let table_bytes = fs::read_to_string(cache.table_path(&key, "todos").unwrap()).unwrap();
        for forbidden in ["alice", "hunter2", "10.0.0.42", "mydb", "postgres://"] {
            assert!(!manifest_bytes.contains(forbidden));
            assert!(!table_bytes.contains(forbidden));
            assert!(
                !cache
                    .manifest_path(&key)
                    .unwrap()
                    .to_string_lossy()
                    .contains(forbidden)
            );
        }

        // Remove table works and is idempotent.
        cache.remove_table(&key, "inventory").unwrap();
        assert!(cache.load_table(&key, "inventory").is_none());
        cache.remove_table(&key, "inventory").unwrap();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_json_and_version_mismatch_fail_soft() {
        let (dir, cache) = unique_temp_cache("corrupt");
        let key = cache_key_for_database_url("postgres://u:p@localhost:5432/db");

        let todos = build_sample_todos_snapshot();
        cache
            .save_manifest(&key, &CachedManifest::new(vec![], None, None))
            .unwrap();
        cache.save_table(&key, &todos).unwrap();

        // Corrupt manifest JSON -> returns None instead of panicking.
        let manifest_path = cache.manifest_path(&key).unwrap();
        fs::write(&manifest_path, b"{not valid json").unwrap();
        assert!(cache.load_manifest(&key).is_none());

        // Version mismatch in table JSON -> returns None.
        let table_path = cache.table_path(&key, "todos").unwrap();
        let mut bad_table = CachedTableSnapshot::new(
            todos.schema.clone(),
            todos.rows.values().cloned().collect(),
        );
        bad_table.version = CACHE_SCHEMA_VERSION + 99;
        fs::write(&table_path, serde_json::to_vec(&bad_table).unwrap()).unwrap();
        assert!(cache.load_table(&key, "todos").is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_path_traversal_in_key_and_table_name() {
        let (dir, cache) = unique_temp_cache("traversal");
        let valid_key = cache_key_for_database_url("postgres://u:p@localhost:5432/db");

        assert!(cache.load_manifest("../escape").is_none());
        assert!(
            cache
                .save_manifest("../escape", &CachedManifest::new(vec![], None, None))
                .is_err()
        );
        assert!(cache.load_table(&valid_key, "../etc/passwd").is_none());
        assert!(cache.load_table(&valid_key, "UpperCase").is_none());

        let mut bad_schema = build_sample_todos_snapshot().schema;
        bad_schema.name = "../escape".to_string();
        assert!(cache.save_raw_table(&valid_key, &bad_schema, &[]).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
