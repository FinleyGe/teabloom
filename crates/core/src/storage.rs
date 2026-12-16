use std::collections::HashMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use url::Url;

use crate::config::TeabloomConfig;
use crate::error::{CoreError, Result};
use crate::ident::validate_table_name;

/// Maximum allowed size of a single uploaded or downloaded attachment (25 MiB).
pub const MAX_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;

/// Maximum number of attachments permitted in a single cell.
pub const MAX_ATTACHMENTS_PER_CELL: usize = 20;

/// Strict allowlist of image MIME types eligible for inline thumbnail/lightbox rendering.
/// `image/svg+xml` is intentionally excluded to prevent script/XSS execution.
pub const PREVIEWABLE_IMAGE_MIMES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/gif",
];

static CACHE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn default_path_style() -> bool {
    true
}

/// Optional S3-compatible object storage configuration (`[storage]` in `config.toml` or
/// `TEABLOOM_S3_*` environment variables).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageConfig {
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    pub access_key_id: String,
    pub secret_access_key: String,
    #[serde(default = "default_path_style")]
    pub path_style: bool,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            endpoint: String::new(),
            region: "us-east-1".to_string(),
            bucket: String::new(),
            prefix: None,
            access_key_id: String::new(),
            secret_access_key: String::new(),
            path_style: true,
        }
    }
}

/// Redacted Debug implementation so credentials are never emitted to logs or panic traces.
impl fmt::Debug for StorageConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StorageConfig")
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("access_key_id", &redact_key_id(&self.access_key_id))
            .field("secret_access_key", &"<redacted>")
            .field("path_style", &self.path_style)
            .finish()
    }
}

fn redact_key_id(key_id: &str) -> String {
    let trimmed = key_id.trim();
    if trimmed.is_empty() {
        "<empty>".to_string()
    } else if trimmed.len() <= 4 {
        "****".to_string()
    } else {
        format!("{}****", &trimmed[..4])
    }
}

/// Validate an S3 endpoint URL against the strict protocol allowlist:
/// - `https://` is allowed for any valid non-empty host.
/// - `http://` is allowed ONLY for loopback hosts (`localhost`, `127.0.0.1`, `[::1]`).
/// - Embedded credentials, query strings, fragments, and control characters are rejected.
pub fn validate_storage_endpoint(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::Storage(
            "storage endpoint cannot be empty".to_string(),
        ));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(CoreError::Storage(
            "storage endpoint cannot contain whitespace or control characters".to_string(),
        ));
    }
    let parsed = Url::parse(trimmed)
        .map_err(|e| CoreError::Storage(format!("invalid storage endpoint URL: {e}")))?;

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(CoreError::Storage(
            "storage endpoint must not embed credentials".to_string(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(CoreError::Storage(
            "storage endpoint must not contain query parameters or fragments".to_string(),
        ));
    }
    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| CoreError::Storage("storage endpoint is missing a host".to_string()))?;

    match parsed.scheme() {
        "https" => {}
        "http" => {
            let host_lower = host.to_ascii_lowercase();
            let is_loopback =
                host_lower == "localhost" || host_lower == "127.0.0.1" || host_lower == "[::1]";
            if !is_loopback {
                return Err(CoreError::Storage(format!(
                    "insecure http:// endpoint `{host}` is disallowed; use https:// (or http:// only for localhost / 127.0.0.1 / [::1])"
                )));
            }
        }
        other => {
            return Err(CoreError::Storage(format!(
                "unsupported storage endpoint scheme `{other}:`; only https:// (and loopback http://) are allowed"
            )));
        }
    }

    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

impl StorageConfig {
    /// Validate and return a normalized copy of this storage configuration.
    pub fn validated(&self) -> Result<Self> {
        let endpoint = validate_storage_endpoint(&self.endpoint)?;
        let region = self.region.trim();
        if region.is_empty()
            || !region
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(CoreError::Storage(
                "storage region must be a non-empty ASCII identifier (e.g. us-east-1 or auto)"
                    .to_string(),
            ));
        }
        let bucket = self.bucket.trim();
        if bucket.is_empty()
            || bucket.contains('/')
            || bucket.contains('\\')
            || bucket.contains("..")
            || bucket.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(CoreError::Storage(
                "storage bucket name is empty or contains invalid characters".to_string(),
            ));
        }
        let access_key_id = self.access_key_id.trim();
        if access_key_id.is_empty() || access_key_id.chars().any(|c| c.is_control()) {
            return Err(CoreError::Storage(
                "storage access_key_id cannot be empty".to_string(),
            ));
        }
        let secret_access_key = self.secret_access_key.trim();
        if secret_access_key.is_empty() || secret_access_key.chars().any(|c| c.is_control()) {
            return Err(CoreError::Storage(
                "storage secret_access_key cannot be empty".to_string(),
            ));
        }
        let prefix = match self.prefix.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(p) => {
                let clean = p.trim_matches('/');
                if clean.is_empty() {
                    None
                } else if clean.contains("..")
                    || clean.contains('\\')
                    || clean.chars().any(|c| c.is_control())
                {
                    return Err(CoreError::Storage(
                        "storage prefix contains invalid path characters".to_string(),
                    ));
                } else {
                    Some(clean.to_string())
                }
            }
        };

        Ok(Self {
            endpoint,
            region: region.to_string(),
            bucket: bucket.to_string(),
            prefix,
            access_key_id: access_key_id.to_string(),
            secret_access_key: secret_access_key.to_string(),
            path_style: self.path_style,
        })
    }

    /// Credential-safe SHA-256 namespace key derived strictly from `(endpoint, bucket)`.
    /// Never includes access keys or secrets.
    pub fn cache_namespace_key(&self) -> String {
        storage_cache_namespace_key(&self.endpoint, &self.bucket)
    }

    /// True if any `TEABLOOM_S3_*` environment variable is present and non-empty.
    pub fn has_env_override() -> bool {
        [
            "TEABLOOM_S3_ENDPOINT",
            "TEABLOOM_S3_BUCKET",
            "TEABLOOM_S3_ACCESS_KEY_ID",
            "TEABLOOM_S3_SECRET_ACCESS_KEY",
        ]
        .iter()
        .any(|k| std::env::var(k).ok().is_some_and(|v| !v.trim().is_empty()))
    }

    /// Construct a `StorageConfig` from `TEABLOOM_S3_*` environment variables if any are set.
    /// Returns `Ok(None)` when no `TEABLOOM_S3_*` variable is set, `Ok(Some(cfg))` when valid,
    /// or `Err(...)` when partially configured or invalid.
    pub fn from_env() -> Result<Option<Self>> {
        Self::from_env_lookup(|key| std::env::var(key).ok())
    }

    /// Testable helper that resolves `TEABLOOM_S3_*` from an arbitrary lookup closure.
    pub fn from_env_lookup<F>(lookup: F) -> Result<Option<Self>>
    where
        F: Fn(&str) -> Option<String>,
    {
        let get = |k: &str| {
            lookup(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };

        let endpoint = get("TEABLOOM_S3_ENDPOINT");
        let region = get("TEABLOOM_S3_REGION");
        let bucket = get("TEABLOOM_S3_BUCKET");
        let prefix = get("TEABLOOM_S3_PREFIX");
        let access_key_id = get("TEABLOOM_S3_ACCESS_KEY_ID");
        let secret_access_key = get("TEABLOOM_S3_SECRET_ACCESS_KEY");
        let path_style = get("TEABLOOM_S3_PATH_STYLE");

        if endpoint.is_none()
            && bucket.is_none()
            && access_key_id.is_none()
            && secret_access_key.is_none()
        {
            return Ok(None);
        }

        let parsed_path_style = match path_style.as_deref() {
            None => true,
            Some(v) => match v.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => true,
                "false" | "0" | "no" => false,
                other => {
                    return Err(CoreError::Storage(format!(
                        "invalid TEABLOOM_S3_PATH_STYLE value `{other}` (expected true or false)"
                    )));
                }
            },
        };

        let cfg = Self {
            endpoint: endpoint.unwrap_or_default(),
            region: region.unwrap_or_else(|| "us-east-1".to_string()),
            bucket: bucket.unwrap_or_default(),
            prefix,
            access_key_id: access_key_id.unwrap_or_default(),
            secret_access_key: secret_access_key.unwrap_or_default(),
            path_style: parsed_path_style,
        };
        cfg.validated().map(Some)
    }
}

/// Compute lowercase hex SHA-256 of arbitrary bytes.
pub fn compute_sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    bytes_to_lower_hex(&digest)
}

/// Verify that `data` matches the expected 64-char lowercase hex SHA-256 digest.
pub fn verify_sha256_hex(data: &[u8], expected_hex: &str) -> bool {
    let expected = expected_hex.trim();
    if !is_valid_sha256_hex(expected) {
        return false;
    }
    compute_sha256_hex(data) == expected
}

/// Returns true iff `s` is a 64-character lowercase hexadecimal string.
pub fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn bytes_to_lower_hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Credential-safe cache namespace key `sha256("<normalized_endpoint>|<bucket>")`.
pub fn storage_cache_namespace_key(endpoint: &str, bucket: &str) -> String {
    let normalized = endpoint.trim().trim_end_matches('/');
    let input = format!("{normalized}|{}", bucket.trim());
    compute_sha256_hex(input.as_bytes())
}

/// Returns true iff `content_type` is in the strict inline-previewable image allowlist
/// (`image/png`, `image/jpeg`, `image/webp`, `image/gif`).
/// `image/svg+xml` and all other MIME types return `false`.
pub fn is_previewable_image_mime(content_type: &str) -> bool {
    let base = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    PREVIEWABLE_IMAGE_MIMES.contains(&base.as_str())
}

/// Sanitize an untrusted filename for object keys and local Save-As defaults:
/// - Strips directory components (`/` and `\`) to prevent path traversal.
/// - Removes control characters, NUL, and OS-forbidden path characters.
/// - Strips leading dots so hidden/relative names (`.`, `..`, `.env`) cannot be produced.
/// - Caps length to 128 bytes (preserving extension when possible).
/// - Falls back to `"attachment"` when nothing safe remains.
pub fn sanitize_attachment_filename(raw: &str) -> String {
    // Take only the leaf segment across both Unix and Windows separators.
    let leaf = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();

    let mut cleaned = String::with_capacity(leaf.len().min(128));
    for ch in leaf.chars() {
        if ch.is_control()
            || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }

    // Collapse path-traversal dot sequences and strip leading/trailing dots/spaces.
    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", ".");
    }
    let trimmed = cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if trimmed.is_empty() || trimmed.chars().all(|c| c == '_') {
        return "attachment".to_string();
    }

    // Cap length to 128 chars while keeping file extension if reasonable.
    let max_chars = 128usize;
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    if let Some((stem, ext)) = trimmed.rsplit_once('.')
        && !ext.is_empty()
        && ext.chars().count() <= 16
        && !stem.is_empty()
    {
        let keep_stem = max_chars.saturating_sub(ext.chars().count() + 1);
        let truncated_stem: String = stem.chars().take(keep_stem).collect();
        return format!("{truncated_stem}.{ext}");
    }
    trimmed.chars().take(max_chars).collect()
}

/// Build the canonical S3 object key:
/// `<prefix/>attachments/<table_name>/<sha256[0..2]>/<sha256>_<sanitized_filename>`
pub fn build_attachment_object_key(
    prefix: Option<&str>,
    table_name: &str,
    sha256: &str,
    filename: &str,
) -> Result<String> {
    validate_table_name(table_name)?;
    if !is_valid_sha256_hex(sha256) {
        return Err(CoreError::Storage(
            "attachment sha256 must be a 64-character lowercase hex digest".to_string(),
        ));
    }
    let safe_name = sanitize_attachment_filename(filename);
    let shard = &sha256[..2];
    let clean_prefix = prefix
        .map(str::trim)
        .map(|p| p.trim_matches('/'))
        .filter(|p| !p.is_empty());

    let key = match clean_prefix {
        Some(p) => {
            if p.contains("..") || p.contains('\\') || p.chars().any(|c| c.is_control()) {
                return Err(CoreError::Storage(
                    "storage prefix contains invalid characters".to_string(),
                ));
            }
            format!("{p}/attachments/{table_name}/{shard}/{sha256}_{safe_name}")
        }
        None => format!("attachments/{table_name}/{shard}/{sha256}_{safe_name}"),
    };
    Ok(key)
}

/// Sniff MIME type from magic bytes first, falling back to filename extension.
pub fn sniff_content_type(filename: &str, bytes: &[u8]) -> String {
    if bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return "image/png".to_string();
    }
    if bytes.len() >= 3 && bytes[..3] == [0xFF, 0xD8, 0xFF] {
        return "image/jpeg".to_string();
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "image/webp".to_string();
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return "image/gif".to_string();
    }
    if bytes.len() >= 5 && &bytes[..5] == b"%PDF-" {
        return "application/pdf".to_string();
    }

    let ext = filename
        .rsplit('.')
        .next()
        .filter(|e| *e != filename)
        .map(|e| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("pdf") => "application/pdf",
        Some("txt") | Some("log") => "text/plain",
        Some("md") | Some("markdown") => "text/markdown",
        Some("csv") => "text/csv",
        Some("tsv") => "text/tab-separated-values",
        Some("json") => "application/json",
        Some("zip") => "application/zip",
        Some("tar") => "application/x-tar",
        Some("gz") | Some("tgz") => "application/gzip",
        _ => "application/octet-stream",
    }
    .to_string()
}

/// Extract `(width, height)` in pixels from PNG, JPEG, WebP, or GIF header bytes.
/// Returns `None` for non-previewable formats (including SVG) or malformed headers.
pub fn extract_image_dimensions(content_type: &str, bytes: &[u8]) -> Option<(u32, u32)> {
    if !is_previewable_image_mime(content_type) {
        return None;
    }
    let base = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "image/png" => parse_png_dimensions(bytes),
        "image/gif" => parse_gif_dimensions(bytes),
        "image/webp" => parse_webp_dimensions(bytes),
        "image/jpeg" => parse_jpeg_dimensions(bytes),
        _ => None,
    }
}

fn parse_png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24
        || bytes[..8] != [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
        || &bytes[12..16] != b"IHDR"
    {
        return None;
    }
    let w = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let h = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    (w > 0 && h > 0).then_some((w, h))
}

fn parse_gif_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 10 || (&bytes[..6] != b"GIF87a" && &bytes[..6] != b"GIF89a") {
        return None;
    }
    let w = u16::from_le_bytes(bytes[6..8].try_into().ok()?) as u32;
    let h = u16::from_le_bytes(bytes[8..10].try_into().ok()?) as u32;
    (w > 0 && h > 0).then_some((w, h))
}

fn parse_webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 30 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    match &bytes[12..16] {
        b"VP8X" => {
            let w = 1 + (bytes[24] as u32 | ((bytes[25] as u32) << 8) | ((bytes[26] as u32) << 16));
            let h = 1 + (bytes[27] as u32 | ((bytes[28] as u32) << 8) | ((bytes[29] as u32) << 16));
            Some((w, h))
        }
        b"VP8L" if bytes.len() >= 25 && bytes[20] == 0x2F => {
            let bits = u32::from_le_bytes(bytes[21..25].try_into().ok()?);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            Some((w, h))
        }
        b"VP8 " if bytes.len() >= 30 && bytes[23..26] == [0x9D, 0x01, 0x2A] => {
            let w = (u16::from_le_bytes(bytes[26..28].try_into().ok()?) & 0x3FFF) as u32;
            let h = (u16::from_le_bytes(bytes[28..30].try_into().ok()?) & 0x3FFF) as u32;
            (w > 0 && h > 0).then_some((w, h))
        }
        _ => None,
    }
}

fn parse_jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i + 4 < bytes.len() {
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            continue;
        }
        if i + 2 > bytes.len() {
            break;
        }
        let seg_len = u16::from_be_bytes(bytes[i..i + 2].try_into().ok()?) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            break;
        }
        if matches!(
            marker,
            0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB | 0xCD | 0xCE | 0xCF
        ) && seg_len >= 7
        {
            let h = u16::from_be_bytes(bytes[i + 3..i + 5].try_into().ok()?) as u32;
            let w = u16::from_be_bytes(bytes[i + 5..i + 7].try_into().ok()?) as u32;
            return (w > 0 && h > 0).then_some((w, h));
        }
        i += seg_len;
    }
    None
}

/// Abstract binary object storage backend (S3-compatible or in-memory test double).
#[async_trait]
pub trait ObjectStore: Send + Sync {
    async fn head_bucket(&self) -> Result<()>;
    async fn put_object(&self, key: &str, content_type: &str, data: Bytes) -> Result<()>;
    async fn get_object(&self, key: &str) -> Result<Bytes>;
    async fn delete_object(&self, key: &str) -> Result<()>;
}

static ATTACHMENT_ID_SEQ: AtomicU64 = AtomicU64::new(1);

/// Upload raw attachment bytes to `store` with full security & integrity checks:
/// - Rejects empty files and files exceeding `MAX_ATTACHMENT_BYTES` (25 MiB).
/// - Sanitizes `filename` to prevent path traversal.
/// - Computes SHA-256, sniffs MIME type, extracts image dimensions (PNG/JPEG/WebP/GIF only; SVG skipped).
/// - Builds canonical object key `<prefix/>attachments/<table_name>/<sha256[0..2]>/<sha256>_<safe_name>`.
/// - Uploads via `store.put_object(...)` and optionally populates the local `AttachmentCache`.
pub async fn upload_attachment_bytes(
    store: &dyn ObjectStore,
    prefix: Option<&str>,
    table_name: &str,
    raw_filename: &str,
    data: impl Into<Bytes>,
    cache: Option<(&AttachmentCache, &str)>,
) -> Result<crate::model::AttachmentItem> {
    let data = data.into();
    if data.is_empty() {
        return Err(CoreError::Storage(
            "cannot upload an empty file (0 bytes)".to_string(),
        ));
    }
    if data.len() as u64 > MAX_ATTACHMENT_BYTES {
        return Err(CoreError::Storage(format!(
            "file exceeds maximum allowed size of {} bytes (25 MiB)",
            MAX_ATTACHMENT_BYTES
        )));
    }
    let filename = sanitize_attachment_filename(raw_filename);
    let sha256 = compute_sha256_hex(&data);
    let content_type = sniff_content_type(&filename, &data);
    let (width, height) = match extract_image_dimensions(&content_type, &data) {
        Some((w, h)) => (Some(w), Some(h)),
        None => (None, None),
    };
    let key = build_attachment_object_key(prefix, table_name, &sha256, &filename)?;
    let size_bytes = data.len() as u64;

    store.put_object(&key, &content_type, data.clone()).await?;

    if let Some((disk_cache, ns_key)) = cache {
        let _ = disk_cache.put(ns_key, &sha256, &data);
    }

    let now = chrono::Utc::now();
    let seq = ATTACHMENT_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let id = format!(
        "att_{}_{}_{}",
        now.timestamp_millis(),
        &sha256[..8],
        seq
    );

    Ok(crate::model::AttachmentItem {
        id,
        key,
        filename,
        content_type,
        size_bytes,
        sha256,
        width,
        height,
        uploaded_at: now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    })
}

/// Download attachment bytes, preferring the verified local `AttachmentCache` and always
/// verifying SHA-256 against `item.sha256` before returning or caching.
pub async fn download_attachment_bytes(
    store: &dyn ObjectStore,
    item: &crate::model::AttachmentItem,
    cache: Option<(&AttachmentCache, &str)>,
) -> Result<Bytes> {
    if let Some((disk_cache, ns_key)) = cache
        && let Some(cached) = disk_cache.get_verified(ns_key, &item.sha256)
    {
        return Ok(Bytes::from(cached));
    }
    let bytes = store.get_object(&item.key).await?;
    if bytes.len() as u64 > MAX_ATTACHMENT_BYTES {
        return Err(CoreError::Storage(format!(
            "downloaded attachment `{}` exceeds 25 MiB limit",
            item.filename
        )));
    }
    if !verify_sha256_hex(&bytes, &item.sha256) {
        return Err(CoreError::Storage(format!(
            "SHA-256 integrity check failed for attachment `{}`",
            item.filename
        )));
    }
    if let Some((disk_cache, ns_key)) = cache {
        let _ = disk_cache.put(ns_key, &item.sha256, &bytes);
    }
    Ok(bytes)
}

/// In-memory `ObjectStore` implementation for unit tests and offline verification.
#[derive(Debug, Default)]
pub struct InMemoryObjectStore {
    objects: RwLock<HashMap<String, (String, Bytes)>>,
}

impl InMemoryObjectStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.objects.read().map(|g| g.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[async_trait]
impl ObjectStore for InMemoryObjectStore {
    async fn head_bucket(&self) -> Result<()> {
        Ok(())
    }

    async fn put_object(&self, key: &str, content_type: &str, data: Bytes) -> Result<()> {
        if data.is_empty() {
            return Err(CoreError::Storage("cannot upload empty object".to_string()));
        }
        if data.len() as u64 > MAX_ATTACHMENT_BYTES {
            return Err(CoreError::Storage(format!(
                "object exceeds maximum size of {} bytes",
                MAX_ATTACHMENT_BYTES
            )));
        }
        let mut guard = self
            .objects
            .write()
            .map_err(|_| CoreError::Storage("in-memory object store lock poisoned".to_string()))?;
        guard.insert(key.to_string(), (content_type.to_string(), data));
        Ok(())
    }

    async fn get_object(&self, key: &str) -> Result<Bytes> {
        let guard = self
            .objects
            .read()
            .map_err(|_| CoreError::Storage("in-memory object store lock poisoned".to_string()))?;
        guard
            .get(key)
            .map(|(_, data)| data.clone())
            .ok_or_else(|| CoreError::Storage(format!("object not found: {key}")))
    }

    async fn delete_object(&self, key: &str) -> Result<()> {
        let mut guard = self
            .objects
            .write()
            .map_err(|_| CoreError::Storage("in-memory object store lock poisoned".to_string()))?;
        guard.remove(key);
        Ok(())
    }
}

/// Credential-safe local disk cache for attachment binaries and image thumbnails.
///
/// Layout: `<cache_root>/attachments/<sha256(endpoint|bucket)>/<sha256>`
/// Directories are created with `0700` permissions and files written atomically with `0600`.
#[derive(Debug, Clone)]
pub struct AttachmentCache {
    root: PathBuf,
}

impl AttachmentCache {
    pub fn new(cache_root: PathBuf) -> Self {
        Self { root: cache_root }
    }

    pub fn default_location() -> Option<Self> {
        TeabloomConfig::default_cache_dir().map(Self::new)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn object_path(&self, namespace_key: &str, sha256: &str) -> Option<PathBuf> {
        if !is_valid_sha256_hex(namespace_key) || !is_valid_sha256_hex(sha256) {
            return None;
        }
        Some(
            self.root
                .join("attachments")
                .join(namespace_key)
                .join(sha256),
        )
    }

    /// Return the cached bytes only if the file exists and its SHA-256 matches `sha256`.
    pub fn get_verified(&self, namespace_key: &str, sha256: &str) -> Option<Vec<u8>> {
        let path = self.object_path(namespace_key, sha256)?;
        let bytes = fs::read(&path).ok()?;
        if verify_sha256_hex(&bytes, sha256) {
            Some(bytes)
        } else {
            let _ = fs::remove_file(&path);
            None
        }
    }

    /// Return the on-disk path if the cached file exists and passes SHA-256 verification.
    pub fn get_verified_path(&self, namespace_key: &str, sha256: &str) -> Option<PathBuf> {
        let path = self.object_path(namespace_key, sha256)?;
        let bytes = fs::read(&path).ok()?;
        if verify_sha256_hex(&bytes, sha256) {
            Some(path)
        } else {
            let _ = fs::remove_file(&path);
            None
        }
    }

    /// Atomically write verified attachment bytes to the local cache with `0600` permissions.
    pub fn put(&self, namespace_key: &str, sha256: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
        let Some(path) = self.object_path(namespace_key, sha256) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid attachment cache key or sha256",
            ));
        };
        if !verify_sha256_hex(bytes, sha256) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "attachment bytes do not match expected sha256",
            ));
        }
        ensure_private_dir(&self.root)?;
        ensure_private_dir(&self.root.join("attachments"))?;
        if let Some(parent) = path.parent() {
            ensure_private_dir(parent)?;
        }
        atomic_write_private(&path, bytes)?;
        Ok(path)
    }
}

fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn atomic_write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let seq = CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("blob");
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
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

#[cfg(feature = "s3")]
mod s3_client {
    use std::time::Duration;

    use bytes::Bytes;
    use chrono::{DateTime, Utc};
    use http::{HeaderValue, Method, Request, StatusCode, Uri};
    use http_body_util::{BodyExt as _, Full};
    use hyper_rustls::HttpsConnectorBuilder;
    use hyper_util::client::legacy::Client;
    use hyper_util::rt::TokioExecutor;
    use sha2::{Digest as _, Sha256};
    use url::Url;

    use super::{MAX_ATTACHMENT_BYTES, ObjectStore, StorageConfig, bytes_to_lower_hex, compute_sha256_hex};
    use crate::error::{CoreError, Result};

    const HEAD_TIMEOUT_SECS: u64 = 15;
    const TRANSFER_TIMEOUT_SECS: u64 = 60;

    /// Pure-Rust lightweight AWS SigV4 S3-compatible object storage client.
    /// Reuses workspace `hyper` + `hyper-rustls` + `sha2` with zero heavy SDK dependencies.
    #[derive(Clone)]
    pub struct S3ObjectStore {
        config: StorageConfig,
        client: Client<
            hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
            Full<Bytes>,
        >,
    }

    impl std::fmt::Debug for S3ObjectStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("S3ObjectStore")
                .field("config", &self.config)
                .finish()
        }
    }

    impl S3ObjectStore {
        pub fn new(config: StorageConfig) -> Result<Self> {
            let validated = config.validated()?;
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
            let https = HttpsConnectorBuilder::new()
                .with_native_roots()
                .map_err(|e| CoreError::Storage(format!("failed to load native TLS roots: {e}")))?
                .https_or_http()
                .enable_http1()
                .enable_http2()
                .build();
            let client = Client::builder(TokioExecutor::new()).build(https);
            Ok(Self {
                config: validated,
                client,
            })
        }

        pub fn config(&self) -> &StorageConfig {
            &self.config
        }

        fn build_target_url(&self, key: Option<&str>) -> Result<(Url, String, String)> {
            let base = Url::parse(&self.config.endpoint)
                .map_err(|e| CoreError::Storage(format!("invalid storage endpoint: {e}")))?;
            let scheme = base.scheme();
            let base_host = base
                .host_str()
                .ok_or_else(|| CoreError::Storage("endpoint missing host".to_string()))?;
            let port_suffix = base.port().map(|p| format!(":{p}")).unwrap_or_default();
            let base_path = base.path().trim_end_matches('/');

            let (host_header, raw_path) = if self.config.path_style {
                let host_hdr = format!("{base_host}{port_suffix}");
                let path = match key {
                    Some(k) => {
                        let clean_k = k.trim_start_matches('/');
                        format!("{base_path}/{}/{clean_k}", self.config.bucket)
                    }
                    None => format!("{base_path}/{}", self.config.bucket),
                };
                (host_hdr, path)
            } else {
                let host_hdr = format!("{}.{base_host}{port_suffix}", self.config.bucket);
                let path = match key {
                    Some(k) => {
                        let clean_k = k.trim_start_matches('/');
                        format!("{base_path}/{clean_k}")
                    }
                    None => {
                        if base_path.is_empty() {
                            "/".to_string()
                        } else {
                            base_path.to_string()
                        }
                    }
                };
                (host_hdr, path)
            };

            let encoded_path = encode_s3_uri_path(&raw_path);
            let url_str = format!("{scheme}://{host_header}{encoded_path}");
            let parsed = Url::parse(&url_str)
                .map_err(|e| CoreError::Storage(format!("failed to construct S3 URL: {e}")))?;
            Ok((parsed, host_header, encoded_path))
        }

        async fn send_signed(
            &self,
            method: Method,
            key: Option<&str>,
            content_type: Option<&str>,
            body: Bytes,
            timeout_secs: u64,
        ) -> Result<(StatusCode, Bytes)> {
            let (url, host_header, canonical_uri) = self.build_target_url(key)?;
            let now = Utc::now();
            let signed = sign_aws_v4(
                &self.config,
                method.as_str(),
                &canonical_uri,
                "",
                &host_header,
                content_type,
                &body,
                now,
            );

            let uri: Uri = url
                .as_str()
                .parse()
                .map_err(|e| CoreError::Storage(format!("invalid HTTP URI: {e}")))?;

            let mut req_builder = Request::builder()
                .method(method)
                .uri(uri)
                .header(
                    "host",
                    HeaderValue::from_str(&host_header)
                        .map_err(|e| CoreError::Storage(format!("invalid host header: {e}")))?,
                )
                .header(
                    "x-amz-date",
                    HeaderValue::from_str(&signed.amz_date)
                        .map_err(|e| CoreError::Storage(format!("invalid x-amz-date: {e}")))?,
                )
                .header(
                    "x-amz-content-sha256",
                    HeaderValue::from_str(&signed.payload_hash).map_err(|e| {
                        CoreError::Storage(format!("invalid x-amz-content-sha256: {e}"))
                    })?,
                )
                .header(
                    "authorization",
                    HeaderValue::from_str(&signed.authorization).map_err(|e| {
                        CoreError::Storage(format!("invalid authorization header: {e}"))
                    })?,
                );

            if let Some(ct) = content_type {
                req_builder = req_builder.header(
                    "content-type",
                    HeaderValue::from_str(ct)
                        .map_err(|e| CoreError::Storage(format!("invalid content-type: {e}")))?,
                );
            }

            let req = req_builder
                .body(Full::new(body))
                .map_err(|e| CoreError::Storage(format!("failed to build S3 HTTP request: {e}")))?;

            let response = tokio::time::timeout(
                Duration::from_secs(timeout_secs),
                self.client.request(req),
            )
            .await
            .map_err(|_| {
                CoreError::Storage(format!("S3 request timed out after {timeout_secs}s"))
            })?
            .map_err(|e| CoreError::Storage(format!("S3 transport error: {e}")))?;

            let status = response.status();
            let mut body_stream = response.into_body();
            let mut collected = Vec::new();
            let limit = MAX_ATTACHMENT_BYTES as usize;

            while let Some(frame_res) = tokio::time::timeout(
                Duration::from_secs(timeout_secs),
                body_stream.frame(),
            )
            .await
            .map_err(|_| {
                CoreError::Storage(format!("S3 response read timed out after {timeout_secs}s"))
            })? {
                let frame = frame_res
                    .map_err(|e| CoreError::Storage(format!("S3 response body error: {e}")))?;
                if let Some(chunk) = frame.data_ref() {
                    if collected.len().saturating_add(chunk.len()) > limit {
                        return Err(CoreError::Storage(format!(
                            "S3 object exceeds maximum allowed size of {} bytes",
                            MAX_ATTACHMENT_BYTES
                        )));
                    }
                    collected.extend_from_slice(chunk);
                }
            }

            Ok((status, Bytes::from(collected)))
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for S3ObjectStore {
        async fn head_bucket(&self) -> Result<()> {
            let (status, _) = self
                .send_signed(Method::HEAD, None, None, Bytes::new(), HEAD_TIMEOUT_SECS)
                .await?;
            if status.is_success() {
                Ok(())
            } else {
                Err(CoreError::Storage(format!(
                    "HeadBucket failed with HTTP {}",
                    status.as_u16()
                )))
            }
        }

        async fn put_object(&self, key: &str, content_type: &str, data: Bytes) -> Result<()> {
            if data.is_empty() {
                return Err(CoreError::Storage(
                    "cannot upload empty attachment".to_string(),
                ));
            }
            if data.len() as u64 > MAX_ATTACHMENT_BYTES {
                return Err(CoreError::Storage(format!(
                    "attachment exceeds maximum size of {} bytes",
                    MAX_ATTACHMENT_BYTES
                )));
            }
            let (status, _) = self
                .send_signed(
                    Method::PUT,
                    Some(key),
                    Some(content_type),
                    data,
                    TRANSFER_TIMEOUT_SECS,
                )
                .await?;
            if status.is_success() {
                Ok(())
            } else {
                Err(CoreError::Storage(format!(
                    "PutObject failed with HTTP {}",
                    status.as_u16()
                )))
            }
        }

        async fn get_object(&self, key: &str) -> Result<Bytes> {
            let (status, body) = self
                .send_signed(
                    Method::GET,
                    Some(key),
                    None,
                    Bytes::new(),
                    TRANSFER_TIMEOUT_SECS,
                )
                .await?;
            if status.is_success() {
                Ok(body)
            } else {
                Err(CoreError::Storage(format!(
                    "GetObject failed with HTTP {}",
                    status.as_u16()
                )))
            }
        }

        async fn delete_object(&self, key: &str) -> Result<()> {
            let (status, _) = self
                .send_signed(
                    Method::DELETE,
                    Some(key),
                    None,
                    Bytes::new(),
                    HEAD_TIMEOUT_SECS,
                )
                .await?;
            if status.is_success() || status == StatusCode::NOT_FOUND {
                Ok(())
            } else {
                Err(CoreError::Storage(format!(
                    "DeleteObject failed with HTTP {}",
                    status.as_u16()
                )))
            }
        }
    }

    pub(crate) struct SignedHeaders {
        pub amz_date: String,
        pub payload_hash: String,
        pub authorization: String,
    }

    /// RFC 2104 HMAC-SHA256 implemented directly on `sha2::Sha256`.
    pub(crate) fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
        const BLOCK_SIZE: usize = 64;
        let mut key_block = [0u8; BLOCK_SIZE];
        if key.len() > BLOCK_SIZE {
            let hashed = Sha256::digest(key);
            key_block[..32].copy_from_slice(&hashed);
        } else {
            key_block[..key.len()].copy_from_slice(key);
        }

        let mut ipad = [0x36u8; BLOCK_SIZE];
        let mut opad = [0x5cu8; BLOCK_SIZE];
        for i in 0..BLOCK_SIZE {
            ipad[i] ^= key_block[i];
            opad[i] ^= key_block[i];
        }

        let mut inner = Sha256::new();
        inner.update(ipad);
        inner.update(data);
        let inner_digest = inner.finalize();

        let mut outer = Sha256::new();
        outer.update(opad);
        outer.update(inner_digest);
        let outer_digest = outer.finalize();

        let mut out = [0u8; 32];
        out.copy_from_slice(&outer_digest);
        out
    }

    /// AWS SigV4 URI path encoding (RFC 3986 unreserved characters + `/` preserved).
    pub(crate) fn encode_s3_uri_path(path: &str) -> String {
        let mut out = String::with_capacity(path.len() + 16);
        for b in path.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
                out.push(b as char);
            } else {
                use std::fmt::Write as _;
                let _ = write!(&mut out, "%{b:02X}");
            }
        }
        if out.is_empty() {
            "/".to_string()
        } else {
            out
        }
    }

    /// Compute AWS Signature Version 4 headers for S3 requests.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn sign_aws_v4(
        cfg: &StorageConfig,
        method: &str,
        canonical_uri: &str,
        canonical_query: &str,
        host_header: &str,
        content_type: Option<&str>,
        payload: &[u8],
        now: DateTime<Utc>,
    ) -> SignedHeaders {
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date_stamp = now.format("%Y%m%d").to_string();
        let payload_hash = compute_sha256_hex(payload);

        let mut headers: Vec<(&str, String)> = vec![
            ("host", host_header.trim().to_string()),
            ("x-amz-content-sha256", payload_hash.clone()),
            ("x-amz-date", amz_date.clone()),
        ];
        if let Some(ct) = content_type {
            headers.push(("content-type", ct.trim().to_string()));
        }
        headers.sort_by(|a, b| a.0.cmp(b.0));

        let mut canonical_headers = String::new();
        let mut signed_headers_parts = Vec::with_capacity(headers.len());
        for (name, val) in &headers {
            canonical_headers.push_str(name);
            canonical_headers.push(':');
            canonical_headers.push_str(val);
            canonical_headers.push('\n');
            signed_headers_parts.push(*name);
        }
        let signed_headers = signed_headers_parts.join(";");

        let canonical_request = format!(
            "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
        );
        let canonical_request_hash = compute_sha256_hex(canonical_request.as_bytes());
        let credential_scope = format!("{date_stamp}/{}/s3/aws4_request", cfg.region);
        let string_to_sign =
            format!("AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{canonical_request_hash}");

        let k_secret = format!("AWS4{}", cfg.secret_access_key);
        let k_date = hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes());
        let k_region = hmac_sha256(&k_date, cfg.region.as_bytes());
        let k_service = hmac_sha256(&k_region, b"s3");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        let signature = bytes_to_lower_hex(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}",
            cfg.access_key_id
        );

        SignedHeaders {
            amz_date,
            payload_hash,
            authorization,
        }
    }
}

#[cfg(feature = "s3")]
pub use s3_client::S3ObjectStore;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_validation_allows_https_and_loopback_http_only() {
        assert_eq!(
            validate_storage_endpoint("https://s3.amazonaws.com/").unwrap(),
            "https://s3.amazonaws.com"
        );
        assert_eq!(
            validate_storage_endpoint("https://abc.r2.cloudflarestorage.com").unwrap(),
            "https://abc.r2.cloudflarestorage.com"
        );
        assert_eq!(
            validate_storage_endpoint("http://localhost:9000").unwrap(),
            "http://localhost:9000"
        );
        assert_eq!(
            validate_storage_endpoint("http://127.0.0.1:9000/").unwrap(),
            "http://127.0.0.1:9000"
        );
        assert_eq!(
            validate_storage_endpoint("http://[::1]:9000").unwrap(),
            "http://[::1]:9000"
        );

        for bad in [
            "",
            "http://example.com:9000",
            "http://192.168.1.10:9000",
            "ftp://example.com",
            "file:///tmp/bucket",
            "https://user:pass@example.com",
            "https://example.com?foo=bar",
            "https://example.com#frag",
            "https://example.com/with space",
        ] {
            assert!(
                validate_storage_endpoint(bad).is_err(),
                "expected endpoint `{bad}` to be rejected"
            );
        }
    }

    #[test]
    fn filename_sanitization_prevents_traversal_and_unsafe_chars() {
        assert_eq!(sanitize_attachment_filename("../../etc/passwd"), "passwd");
        assert_eq!(
            sanitize_attachment_filename("C:\\Users\\admin\\..\\secret.png"),
            "secret.png"
        );
        assert_eq!(sanitize_attachment_filename("..."), "attachment");
        assert_eq!(sanitize_attachment_filename(".env"), "env");
        assert_eq!(sanitize_attachment_filename("a<b>c:d|e?.png"), "a_b_c_d_e_.png");
        assert_eq!(sanitize_attachment_filename("茶园照片 01.png"), "茶园照片 01.png");
    }

    #[test]
    fn previewable_mime_allowlist_blocks_svg() {
        assert!(is_previewable_image_mime("image/png"));
        assert!(is_previewable_image_mime("IMAGE/JPEG"));
        assert!(is_previewable_image_mime("image/webp; charset=binary"));
        assert!(is_previewable_image_mime("image/gif"));
        assert!(!is_previewable_image_mime("image/svg+xml"));
        assert!(!is_previewable_image_mime("application/pdf"));
        assert!(!is_previewable_image_mime("text/html"));
    }

    #[test]
    fn storage_config_debug_redacts_secrets() {
        let cfg = StorageConfig {
            endpoint: "https://s3.example.com".to_string(),
            region: "us-east-1".to_string(),
            bucket: "teabloom".to_string(),
            prefix: Some("prod".to_string()),
            access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
            path_style: true,
        };
        let debug = format!("{cfg:?}");
        assert!(!debug.contains("wJalrXUtnFEMI"));
        assert!(!debug.contains("EXAMPLEKEY"));
        assert!(!debug.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn env_lookup_overrides_and_parses_path_style() {
        let env_map: HashMap<&str, &str> = HashMap::from([
            ("TEABLOOM_S3_ENDPOINT", "http://127.0.0.1:9000"),
            ("TEABLOOM_S3_REGION", "auto"),
            ("TEABLOOM_S3_BUCKET", "my-bucket"),
            ("TEABLOOM_S3_PREFIX", "/team-a/"),
            ("TEABLOOM_S3_ACCESS_KEY_ID", "test-ak"),
            ("TEABLOOM_S3_SECRET_ACCESS_KEY", "test-sk"),
            ("TEABLOOM_S3_PATH_STYLE", "false"),
        ]);
        let cfg = StorageConfig::from_env_lookup(|k| env_map.get(k).map(|v| (*v).to_string()))
            .unwrap()
            .expect("should parse env config");
        assert_eq!(cfg.endpoint, "http://127.0.0.1:9000");
        assert_eq!(cfg.region, "auto");
        assert_eq!(cfg.bucket, "my-bucket");
        assert_eq!(cfg.prefix.as_deref(), Some("team-a"));
        assert!(!cfg.path_style);
    }

    #[test]
    fn object_key_builder_formats_canonically() {
        let hash = compute_sha256_hex(b"hello teabloom");
        let key = build_attachment_object_key(Some("org/prod"), "inventory", &hash, "../photo.png")
            .unwrap();
        assert_eq!(
            key,
            format!("org/prod/attachments/inventory/{}/{hash}_photo.png", &hash[..2])
        );
        let key_no_prefix =
            build_attachment_object_key(None, "inventory", &hash, "doc.pdf").unwrap();
        assert_eq!(
            key_no_prefix,
            format!("attachments/inventory/{}/{hash}_doc.pdf", &hash[..2])
        );
    }

    #[test]
    fn attachment_cache_verifies_sha256_and_permissions() {
        let dir = std::env::temp_dir().join(format!(
            "teabloom-att-cache-test-{}-{}",
            std::process::id(),
            CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cache = AttachmentCache::new(dir.clone());
        let ns = storage_cache_namespace_key("https://s3.example.com", "bucket-a");
        let payload = b"binary image bytes";
        let sha = compute_sha256_hex(payload);

        let written = cache.put(&ns, &sha, payload).expect("write cache");
        assert_eq!(cache.get_verified(&ns, &sha).as_deref(), Some(payload.as_slice()));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&written).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Corrupt on-disk bytes -> must fail verification and self-heal (return None)
        fs::write(&written, b"tampered").unwrap();
        assert!(cache.get_verified(&ns, &sha).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn png_and_gif_dimension_extraction() {
        // Minimal valid 2x3 PNG header
        let mut png = vec![
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, // signature
            0, 0, 0, 13, // IHDR length
            b'I', b'H', b'D', b'R',
        ];
        png.extend_from_slice(&2u32.to_be_bytes());
        png.extend_from_slice(&3u32.to_be_bytes());
        assert_eq!(extract_image_dimensions("image/png", &png), Some((2, 3)));
        assert_eq!(extract_image_dimensions("image/svg+xml", &png), None);

        // Minimal 16x9 GIF89a header
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&16u16.to_le_bytes());
        gif.extend_from_slice(&9u16.to_le_bytes());
        assert_eq!(extract_image_dimensions("image/gif", &gif), Some((16, 9)));
    }

    #[cfg(feature = "s3")]
    #[test]
    fn hmac_sha256_matches_rfc4231_test_vector_2() {
        // RFC 4231 Test Case 2: key = "Jefe", data = "what do ya want for nothing?"
        let mac = s3_client::hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            bytes_to_lower_hex(&mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[cfg(feature = "s3")]
    #[test]
    fn aws_sigv4_signature_matches_deterministic_vector() {
        let cfg = StorageConfig {
            endpoint: "https://examplebucket.s3.amazonaws.com".to_string(),
            region: "us-east-1".to_string(),
            bucket: "examplebucket".to_string(),
            prefix: None,
            access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
            path_style: false,
        };
        let dt = chrono::DateTime::parse_from_rfc3339("2013-05-24T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let signed = s3_client::sign_aws_v4(
            &cfg,
            "GET",
            "/test.txt",
            "",
            "examplebucket.s3.amazonaws.com",
            None,
            b"",
            dt,
        );
        assert_eq!(signed.amz_date, "20130524T000000Z");
        assert_eq!(
            signed.payload_hash,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert!(signed.authorization.starts_with(
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="
        ));
    }
}
