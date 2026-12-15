use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use chrono::{DateTime, Utc};
use http::{HeaderValue, Request, Uri};
use http_body_util::{BodyExt as _, Empty};
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use url::Url;

/// Repository owner/name for official Teabloom releases.
pub const REPO_OWNER: &str = "FinleyGe";
pub const REPO_NAME: &str = "teabloom";

/// Supported schema version of `release-manifest.json`.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Minimum interval (24 hours) between automatic background update checks on startup.
pub const AUTO_CHECK_INTERVAL_SECS: i64 = 24 * 60 * 60;

/// Startup delay before triggering the silent background update check.
pub const DEFAULT_STARTUP_CHECK_DELAY_SECS: u64 = 5;

/// Strict HTTPS host allowlist for all manifest fetches, asset downloads, redirects, and release URLs.
pub const ALLOWED_UPDATE_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

const MAX_REDIRECTS: usize = 5;
const MANIFEST_TIMEOUT_SECS: u64 = 15;
const DOWNLOAD_IDLE_TIMEOUT_SECS: u64 = 30;
const MAX_MANIFEST_BYTES: usize = 256 * 1024;
const MAX_ASSET_BYTES: u64 = 512 * 1024 * 1024;
const SWAP_PID_WAIT_TIMEOUT_SECS: u64 = 15;

static PROBE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Return the running Teabloom application version.
///
/// Honors compile-time `TEABLOOM_BUILD_VERSION` (used by CI nightly prerelease builds such as
/// `0.1.1-nightly.20261215.42`) and defaults to `CARGO_PKG_VERSION`.
pub fn current_app_version() -> &'static str {
    option_env!("TEABLOOM_BUILD_VERSION")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(env!("CARGO_PKG_VERSION"))
}

/// User-selectable update channel (persisted in `config.toml`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Nightly,
}

impl UpdateChannel {
    pub fn from_config_str(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("nightly") | Some("prerelease") => Self::Nightly,
            _ => Self::Stable,
        }
    }

    pub fn as_config_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Nightly => "nightly",
        }
    }

    /// Official Release Asset URL for `release-manifest.json` (bypasses GitHub REST API rate limits).
    pub fn default_manifest_url(self) -> &'static str {
        match self {
            Self::Stable => {
                "https://github.com/FinleyGe/teabloom/releases/latest/download/release-manifest.json"
            }
            Self::Nightly => {
                "https://github.com/FinleyGe/teabloom/releases/download/nightly/release-manifest.json"
            }
        }
    }

    /// Official GitHub Releases web page URL for manual download fallback.
    pub fn default_releases_url(self) -> &'static str {
        match self {
            Self::Stable => "https://github.com/FinleyGe/teabloom/releases/latest",
            Self::Nightly => "https://github.com/FinleyGe/teabloom/releases/tag/nightly",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub schema_version: u32,
    pub version: String,
    pub tag: String,
    pub channel: UpdateChannel,
    pub published_at: String,
    pub min_macos: String,
    pub release_url: String,
    #[serde(default)]
    pub notes_summary: String,
    pub assets: ReleaseAssets,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAssets {
    #[serde(default)]
    pub macos_arm64: Option<ReleaseAsset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linux_x86_64: Option<ReleaseAsset>,
}

impl ReleaseAssets {
    /// Return the release asset for a given `(os, arch)` pair (`std::env::consts::{OS, ARCH}`).
    pub fn for_platform(&self, os: &str, arch: &str) -> Option<&ReleaseAsset> {
        match (os, arch) {
            ("macos", "aarch64") => self.macos_arm64.as_ref(),
            ("linux", "x86_64") => self.linux_x86_64.as_ref(),
            _ => None,
        }
    }

    /// Return the release asset matching the currently running platform, if available.
    pub fn current_platform(&self) -> Option<&ReleaseAsset> {
        self.for_platform(std::env::consts::OS, std::env::consts::ARCH)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
    pub sha256: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateAvailability {
    UpToDate {
        current_version: String,
        latest_version: String,
    },
    Available {
        current_version: String,
        manifest: Box<ReleaseManifest>,
    },
}

/// Whether the current process environment supports safe in-place macOS `.app` replacement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeInstallCapability {
    Supported { app_bundle_path: PathBuf },
    UnsupportedPlatform { os: &'static str, arch: &'static str },
    NotAppBundle { exe_path: PathBuf },
    AppTranslocation { app_bundle_path: PathBuf },
    ReadOnlyVolume { app_bundle_path: PathBuf },
    NotWritable { app_bundle_path: PathBuf, reason: String },
}

impl RuntimeInstallCapability {
    pub fn can_install_in_place(&self) -> bool {
        matches!(self, Self::Supported { .. })
    }

    pub fn app_bundle_path(&self) -> Option<&Path> {
        match self {
            Self::Supported { app_bundle_path }
            | Self::AppTranslocation { app_bundle_path }
            | Self::ReadOnlyVolume { app_bundle_path }
            | Self::NotWritable {
                app_bundle_path, ..
            } => Some(app_bundle_path.as_path()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateErrorKind {
    OfflineOrDns,
    Timeout,
    RateLimited,
    HttpStatus,
    UntrustedUrl,
    InvalidManifest,
    ChecksumMismatch,
    ArchiveExtractionFailed,
    InvalidAppBundle,
    Cancelled,
    PermissionDenied,
    InstallLaunchFailed,
    Io,
}

#[derive(Debug, Clone, Error)]
#[error("{message}")]
pub struct UpdateError {
    pub kind: UpdateErrorKind,
    pub status_code: Option<u16>,
    pub message: String,
}

impl UpdateError {
    pub fn new(kind: UpdateErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            status_code: None,
            message: message.into(),
        }
    }

    pub fn http_status(code: u16, message: impl Into<String>) -> Self {
        Self {
            kind: if code == 403 || code == 429 {
                UpdateErrorKind::RateLimited
            } else {
                UpdateErrorKind::HttpStatus
            },
            status_code: Some(code),
            message: message.into(),
        }
    }
}

/// Download & staging output ready for atomic swap + restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpdate {
    pub version: String,
    pub staged_app_path: PathBuf,
    pub manifest: ReleaseManifest,
}

/// Progress snapshot emitted during streaming download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadProgress {
    pub received_bytes: u64,
    pub total_bytes: Option<u64>,
}

/// URL validation policy. Production strictly requires HTTPS + exact host allowlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlPolicy {
    Production,
    #[cfg(test)]
    LoopbackForTest,
}

/// Validate a URL against the strict HTTPS host allowlist.
///
/// Rejects non-HTTPS schemes, embedded credentials (`user:pass@`), invalid hosts,
/// and any host not exactly matching [`ALLOWED_UPDATE_HOSTS`].
pub fn validate_update_url(raw: &str) -> Result<Url, UpdateError> {
    validate_update_url_with_policy(raw, UrlPolicy::Production)
}

pub fn validate_update_url_with_policy(raw: &str, policy: UrlPolicy) -> Result<Url, UpdateError> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed).map_err(|_| {
        UpdateError::new(
            UpdateErrorKind::UntrustedUrl,
            "Invalid update URL format",
        )
    })?;

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(UpdateError::new(
            UpdateErrorKind::UntrustedUrl,
            "Update URL must not contain embedded credentials",
        ));
    }

    match policy {
        UrlPolicy::Production => {
            if parsed.scheme() != "https" {
                return Err(UpdateError::new(
                    UpdateErrorKind::UntrustedUrl,
                    "Update URL must use HTTPS",
                ));
            }
            let host = parsed
                .host_str()
                .map(str::to_ascii_lowercase)
                .ok_or_else(|| {
                    UpdateError::new(UpdateErrorKind::UntrustedUrl, "Update URL has no host")
                })?;
            if !ALLOWED_UPDATE_HOSTS.iter().any(|allowed| *allowed == host) {
                return Err(UpdateError::new(
                    UpdateErrorKind::UntrustedUrl,
                    format!("Update URL host `{host}` is not in the trusted GitHub allowlist"),
                ));
            }
        }
        #[cfg(test)]
        UrlPolicy::LoopbackForTest => {
            let scheme_ok = matches!(parsed.scheme(), "http" | "https");
            let host_ok = parsed
                .host_str()
                .is_some_and(|h| h == "127.0.0.1" || h == "localhost");
            if !scheme_ok || !host_ok {
                return Err(UpdateError::new(
                    UpdateErrorKind::UntrustedUrl,
                    "Test URL policy only allows loopback HTTP(S)",
                ));
            }
        }
    }

    Ok(parsed)
}

/// Parse a SemVer version string, stripping an optional leading `v`.
pub fn parse_version(raw: &str) -> Result<Version, UpdateError> {
    let clean = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    Version::parse(clean).map_err(|err| {
        UpdateError::new(
            UpdateErrorKind::InvalidManifest,
            format!("Invalid semantic version `{raw}`: {err}"),
        )
    })
}

/// Returns `true` strictly when `remote` is a newer SemVer version than `current`.
///
/// Prevents downgrade or same-version update loops. On the `Stable` channel, prerelease
/// remote versions are rejected.
pub fn is_remote_newer(
    current: &str,
    remote: &str,
    channel: UpdateChannel,
) -> Result<bool, UpdateError> {
    let cur = parse_version(current)?;
    let rem = parse_version(remote)?;
    if channel == UpdateChannel::Stable && !rem.pre.is_empty() {
        return Ok(false);
    }
    Ok(rem > cur)
}

/// Evaluate whether an automatic startup update check should run under the 24-hour throttle.
pub fn should_auto_check(
    auto_enabled: bool,
    last_checked_at: Option<&str>,
    now: DateTime<Utc>,
) -> bool {
    if !auto_enabled {
        return false;
    }
    let Some(raw) = last_checked_at.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let Ok(last) = DateTime::parse_from_rfc3339(raw) else {
        return true;
    };
    let elapsed_secs = now.signed_duration_since(last.with_timezone(&Utc)).num_seconds();
    elapsed_secs >= AUTO_CHECK_INTERVAL_SECS
}

/// Validate a parsed `ReleaseManifest` against schema version, channel policy, SemVer,
/// SHA-256 format, safe asset filename, and URL allowlist.
pub fn validate_manifest(
    manifest: &ReleaseManifest,
    requested_channel: UpdateChannel,
    policy: UrlPolicy,
) -> Result<(), UpdateError> {
    if manifest.schema_version != MANIFEST_SCHEMA_VERSION {
        return Err(UpdateError::new(
            UpdateErrorKind::InvalidManifest,
            format!(
                "Unsupported manifest schema_version {} (expected {})",
                manifest.schema_version, MANIFEST_SCHEMA_VERSION
            ),
        ));
    }

    let parsed_ver = parse_version(&manifest.version)?;
    if requested_channel == UpdateChannel::Stable
        && (manifest.channel != UpdateChannel::Stable || !parsed_ver.pre.is_empty())
    {
        return Err(UpdateError::new(
            UpdateErrorKind::InvalidManifest,
            "Stable channel received a non-stable or prerelease manifest",
        ));
    }

    validate_update_url_with_policy(&manifest.release_url, policy)?;

    if let Some(asset) = &manifest.assets.macos_arm64 {
        validate_platform_asset("macos_arm64", asset, ".zip", policy)?;
    }
    if let Some(asset) = &manifest.assets.linux_x86_64 {
        validate_platform_asset("linux_x86_64", asset, ".tar.gz", policy)?;
    }

    Ok(())
}

fn validate_platform_asset(
    platform_label: &str,
    asset: &ReleaseAsset,
    expected_ext: &str,
    policy: UrlPolicy,
) -> Result<(), UpdateError> {
    validate_safe_asset_filename_with_ext(&asset.name, expected_ext)?;
    validate_update_url_with_policy(&asset.url, policy)?;
    if !is_valid_sha256_hex(&asset.sha256) {
        return Err(UpdateError::new(
            UpdateErrorKind::InvalidManifest,
            format!("Manifest {platform_label} asset has an invalid SHA-256 digest"),
        ));
    }
    if asset.size_bytes == 0 || asset.size_bytes > MAX_ASSET_BYTES {
        return Err(UpdateError::new(
            UpdateErrorKind::InvalidManifest,
            format!("Manifest {platform_label} asset size is out of allowed bounds"),
        ));
    }
    Ok(())
}

fn validate_safe_asset_filename_with_ext(name: &str, expected_ext: &str) -> Result<(), UpdateError> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.len() <= expected_ext.len()
        || trimmed.starts_with('.')
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.contains('\0')
        || !trimmed.ends_with(expected_ext)
    {
        return Err(UpdateError::new(
            UpdateErrorKind::InvalidManifest,
            format!("Unsafe asset filename `{name}` (expected `*{expected_ext}`)"),
        ));
    }
    Ok(())
}

fn validate_safe_asset_filename(name: &str) -> Result<(), UpdateError> {
    validate_safe_asset_filename_with_ext(name, ".zip")
        .or_else(|_| validate_safe_asset_filename_with_ext(name, ".tar.gz"))
}

pub fn is_valid_sha256_hex(raw: &str) -> bool {
    let s = raw.trim();
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Stream-hash a file on disk and return lowercase 64-character SHA-256 hex digest.
pub fn compute_file_sha256(path: &Path) -> Result<String, UpdateError> {
    let mut file = File::open(path).map_err(|err| {
        UpdateError::new(
            UpdateErrorKind::Io,
            format!("Failed to open file for SHA-256 verification: {err}"),
        )
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|err| {
            UpdateError::new(
                UpdateErrorKind::Io,
                format!("Failed reading file for SHA-256 verification: {err}"),
            )
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Verify a file's SHA-256 digest matches `expected_hex` (case-insensitive hex).
pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<(), UpdateError> {
    if !is_valid_sha256_hex(expected_hex) {
        return Err(UpdateError::new(
            UpdateErrorKind::ChecksumMismatch,
            "Expected SHA-256 digest is malformed",
        ));
    }
    let actual = compute_file_sha256(path)?;
    let expected_lower = expected_hex.trim().to_ascii_lowercase();
    if actual != expected_lower {
        return Err(UpdateError::new(
            UpdateErrorKind::ChecksumMismatch,
            format!("SHA-256 mismatch (expected {expected_lower}, got {actual})"),
        ));
    }
    Ok(())
}

/// Extract the `<string>` value for a `<key>` inside an Apple XML `Info.plist`.
pub fn extract_plist_string(plist_xml: &str, key: &str) -> Option<String> {
    let key_tag = format!("<key>{key}</key>");
    let key_pos = plist_xml.find(&key_tag)?;
    let rest = &plist_xml[key_pos + key_tag.len()..];
    let open = rest.find("<string>")?;
    let after_open = &rest[open + "<string>".len()..];
    let close = after_open.find("</string>")?;
    Some(after_open[..close].trim().to_string())
}

/// Verify that an extracted staged `Teabloom.app` bundle is structurally complete and matches
/// the expected release version (ensuring both `teabloom` and `teabloom-mcp` are present).
pub fn validate_staged_app_bundle(
    staged_app: &Path,
    expected_version: &str,
) -> Result<(), UpdateError> {
    if !staged_app.is_dir() {
        return Err(UpdateError::new(
            UpdateErrorKind::InvalidAppBundle,
            "Staged Teabloom.app directory is missing",
        ));
    }

    let plist_path = staged_app.join("Contents").join("Info.plist");
    let app_bin = staged_app.join("Contents").join("MacOS").join("teabloom");
    let mcp_bin = staged_app
        .join("Contents")
        .join("MacOS")
        .join("teabloom-mcp");

    for (label, path, require_exec) in [
        ("Contents/Info.plist", &plist_path, false),
        ("Contents/MacOS/teabloom", &app_bin, true),
        ("Contents/MacOS/teabloom-mcp", &mcp_bin, true),
    ] {
        let meta = fs::symlink_metadata(path).map_err(|_| {
            UpdateError::new(
                UpdateErrorKind::InvalidAppBundle,
                format!("Staged bundle is missing required file `{label}`"),
            )
        })?;
        if !meta.file_type().is_file() {
            return Err(UpdateError::new(
                UpdateErrorKind::InvalidAppBundle,
                format!("Staged bundle entry `{label}` is not a regular file"),
            ));
        }
        #[cfg(unix)]
        if require_exec {
            use std::os::unix::fs::PermissionsExt as _;
            if meta.permissions().mode() & 0o111 == 0 {
                return Err(UpdateError::new(
                    UpdateErrorKind::InvalidAppBundle,
                    format!("Staged binary `{label}` is not executable"),
                ));
            }
        }
        #[cfg(not(unix))]
        let _ = require_exec;
    }

    let plist_xml = fs::read_to_string(&plist_path).map_err(|err| {
        UpdateError::new(
            UpdateErrorKind::InvalidAppBundle,
            format!("Failed to read staged Info.plist: {err}"),
        )
    })?;
    let found_version = extract_plist_string(&plist_xml, "CFBundleShortVersionString")
        .ok_or_else(|| {
            UpdateError::new(
                UpdateErrorKind::InvalidAppBundle,
                "Staged Info.plist is missing CFBundleShortVersionString",
            )
        })?;
    let expected_clean = expected_version
        .trim()
        .strip_prefix('v')
        .unwrap_or(expected_version.trim());
    let found_clean = found_version
        .trim()
        .strip_prefix('v')
        .unwrap_or(found_version.trim());
    if found_clean != expected_clean {
        return Err(UpdateError::new(
            UpdateErrorKind::InvalidAppBundle,
            format!(
                "Staged Info.plist version `{found_clean}` does not match manifest version `{expected_clean}`"
            ),
        ));
    }

    Ok(())
}

/// Detect whether the current runtime process can perform an in-place macOS arm64 `.app` update.
pub fn detect_current_install_capability() -> RuntimeInstallCapability {
    let exe_path = std::env::current_exe().unwrap_or_default();
    detect_install_capability(&exe_path, std::env::consts::OS, std::env::consts::ARCH)
}

/// Pure, testable preflight detector for in-place macOS arm64 `.app` replacement.
pub fn detect_install_capability(
    exe_path: &Path,
    os: &'static str,
    arch: &'static str,
) -> RuntimeInstallCapability {
    if os != "macos" || arch != "aarch64" {
        return RuntimeInstallCapability::UnsupportedPlatform { os, arch };
    }

    let Some(app_bundle_path) = resolve_app_bundle_from_exe(exe_path) else {
        return RuntimeInstallCapability::NotAppBundle {
            exe_path: exe_path.to_path_buf(),
        };
    };

    let bundle_str = app_bundle_path.to_string_lossy();
    if bundle_str.contains("/AppTranslocation/") {
        return RuntimeInstallCapability::AppTranslocation { app_bundle_path };
    }

    let Some(parent_dir) = app_bundle_path.parent() else {
        return RuntimeInstallCapability::NotWritable {
            app_bundle_path,
            reason: "Application bundle has no parent directory".to_string(),
        };
    };

    if let Err(err) = probe_directory_writable(parent_dir) {
        if bundle_str.starts_with("/Volumes/") {
            return RuntimeInstallCapability::ReadOnlyVolume { app_bundle_path };
        }
        return RuntimeInstallCapability::NotWritable {
            app_bundle_path,
            reason: err.to_string(),
        };
    }

    RuntimeInstallCapability::Supported { app_bundle_path }
}

/// Extract `<Path>/Teabloom.app` when `exe_path` has shape `.../*.app/Contents/MacOS/<bin>`.
pub fn resolve_app_bundle_from_exe(exe_path: &Path) -> Option<PathBuf> {
    let macos_dir = exe_path.parent()?;
    if macos_dir.file_name().and_then(|s| s.to_str()) != Some("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name().and_then(|s| s.to_str()) != Some("Contents") {
        return None;
    }
    let app_dir = contents_dir.parent()?;
    let ext = app_dir.extension().and_then(|s| s.to_str())?;
    if !ext.eq_ignore_ascii_case("app") {
        return None;
    }
    Some(app_dir.to_path_buf())
}

fn probe_directory_writable(dir: &Path) -> std::io::Result<()> {
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(
        ".teabloom-update-probe-{}-{seq}",
        std::process::id()
    ));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let file = opts.open(&probe)?;
    drop(file);
    let _ = fs::remove_file(&probe);
    Ok(())
}

/// Default local updates staging directory (`<cache_dir>/updates`).
pub fn default_updates_cache_dir() -> Option<PathBuf> {
    crate::config::TeabloomConfig::default_cache_dir().map(|dir| dir.join("updates"))
}

/// Remove stale `<Target.app>.bak-*` backup bundles left after a successful restart and clean
/// old version staging directories under `updates_cache_dir`.
pub fn cleanup_stale_update_artifacts(app_bundle_path: Option<&Path>, updates_cache_dir: &Path) {
    if let Some(app_path) = app_bundle_path
        && let (Some(parent), Some(app_name)) = (
            app_path.parent(),
            app_path.file_name().and_then(|n| n.to_str()),
        )
    {
        let prefix = format!("{app_name}.bak-");
        if let Ok(entries) = fs::read_dir(parent) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str()
                    && name.starts_with(&prefix)
                {
                    let path = entry.path();
                    if path.is_dir() {
                        let _ = fs::remove_dir_all(&path);
                    } else {
                        let _ = fs::remove_file(&path);
                    }
                }
            }
        }
    }

    if updates_cache_dir.is_dir()
        && let Ok(entries) = fs::read_dir(updates_cache_dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

/// Parameters for generating the detached POSIX `sh` atomic swap + rollback helper script.
#[derive(Debug, Clone)]
pub struct SwapScriptConfig {
    pub old_pid: u32,
    pub target_app: PathBuf,
    pub staged_app: PathBuf,
    pub backup_app: PathBuf,
    pub wait_timeout_secs: u64,
}

/// Single-quote a string safely for POSIX `sh` (`'` -> `'\''`).
pub fn shell_single_quote(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    out.push('\'');
    for ch in input.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Generate a self-contained POSIX `sh` script that:
/// 1. Waits up to `wait_timeout_secs` for `old_pid` to exit (aborts cleanly if still alive).
/// 2. Backs up `target_app` to `backup_app`.
/// 3. Atomically moves `staged_app` into `target_app` and verifies both `teabloom` and `teabloom-mcp`.
/// 4. Rolls back `backup_app` -> `target_app` on ANY swap or verification failure.
/// 5. Best-effort removes `com.apple.quarantine` on the verified new bundle and relaunches it via `open -n`.
pub fn generate_swap_script(cfg: &SwapScriptConfig) -> String {
    let target = shell_single_quote(&cfg.target_app.to_string_lossy());
    let staged = shell_single_quote(&cfg.staged_app.to_string_lossy());
    let backup = shell_single_quote(&cfg.backup_app.to_string_lossy());
    let max_ticks = cfg.wait_timeout_secs.max(1).saturating_mul(5);

    format!(
        r#"#!/bin/sh
set -eu

OLD_PID={old_pid}
TARGET_APP={target}
STAGED_APP={staged}
BACKUP_APP={backup}
MAX_TICKS={max_ticks}

ticks=0
while kill -0 "$OLD_PID" 2>/dev/null; do
    if [ "$ticks" -ge "$MAX_TICKS" ]; then
        exit 1
    fi
    sleep 0.2
    ticks=$((ticks + 1))
done

if [ ! -d "$TARGET_APP" ]; then
    exit 1
fi

if [ -e "$BACKUP_APP" ]; then
    rm -rf "$BACKUP_APP"
fi

mv "$TARGET_APP" "$BACKUP_APP"

if ! mv "$STAGED_APP" "$TARGET_APP"; then
    rm -rf "$TARGET_APP" 2>/dev/null || true
    mv "$BACKUP_APP" "$TARGET_APP" 2>/dev/null || true
    exit 1
fi

if [ ! -x "$TARGET_APP/Contents/MacOS/teabloom" ] || [ ! -x "$TARGET_APP/Contents/MacOS/teabloom-mcp" ]; then
    rm -rf "$TARGET_APP" 2>/dev/null || true
    mv "$BACKUP_APP" "$TARGET_APP" 2>/dev/null || true
    exit 1
fi

if command -v xattr >/dev/null 2>&1; then
    xattr -dr com.apple.quarantine "$TARGET_APP" 2>/dev/null || true
fi

if [ "${{TEABLOOM_UPDATER_NO_RELAUNCH:-0}}" != "1" ] && command -v open >/dev/null 2>&1; then
    open -n "$TARGET_APP"
fi

rm -f "$0" 2>/dev/null || true
"#,
        old_pid = cfg.old_pid,
    )
}

/// Write and spawn a detached POSIX `sh` swap helper process for `target_app` and `staged_app`.
///
/// The caller should immediately quit the current application process after this returns `Ok(())`.
pub fn launch_detached_swap_helper(
    target_app: &Path,
    staged_app: &Path,
    expected_version: &str,
    updates_cache_dir: &Path,
) -> Result<PathBuf, UpdateError> {
    // Re-validate staged bundle and target parent writability right before spawning helper.
    validate_staged_app_bundle(staged_app, expected_version)?;
    let parent = target_app.parent().ok_or_else(|| {
        UpdateError::new(
            UpdateErrorKind::PermissionDenied,
            "Target application bundle has no parent directory",
        )
    })?;
    probe_directory_writable(parent).map_err(|err| {
        UpdateError::new(
            UpdateErrorKind::PermissionDenied,
            format!("Target directory is not writable: {err}"),
        )
    })?;

    ensure_private_dir(updates_cache_dir).map_err(|err| {
        UpdateError::new(
            UpdateErrorKind::Io,
            format!("Failed to prepare updates directory: {err}"),
        )
    })?;

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let app_name = target_app
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Teabloom.app");
    let backup_app = parent.join(format!("{app_name}.bak-{ts}"));

    let cfg = SwapScriptConfig {
        old_pid: std::process::id(),
        target_app: target_app.to_path_buf(),
        staged_app: staged_app.to_path_buf(),
        backup_app,
        wait_timeout_secs: SWAP_PID_WAIT_TIMEOUT_SECS,
    };
    let script_body = generate_swap_script(&cfg);
    let script_path = updates_cache_dir.join(format!("apply-update-{}.sh", std::process::id()));

    {
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o700);
        }
        let mut f = opts.open(&script_path).map_err(|err| {
            UpdateError::new(
                UpdateErrorKind::InstallLaunchFailed,
                format!("Failed to write update helper script: {err}"),
            )
        })?;
        f.write_all(script_body.as_bytes()).map_err(|err| {
            UpdateError::new(
                UpdateErrorKind::InstallLaunchFailed,
                format!("Failed to write update helper script contents: {err}"),
            )
        })?;
        f.sync_all().map_err(|err| {
            UpdateError::new(
                UpdateErrorKind::InstallLaunchFailed,
                format!("Failed to sync update helper script: {err}"),
            )
        })?;
    }

    let mut cmd = std::process::Command::new("/bin/sh");
    cmd.arg(&script_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // SAFETY: `setsid()` is async-signal-safe and detaches the helper into its own session
        // so quitting Teabloom.app does not SIGHUP or terminate the swap script.
        unsafe {
            cmd.pre_exec(|| {
                if libc_setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    cmd.spawn().map_err(|err| {
        let _ = fs::remove_file(&script_path);
        UpdateError::new(
            UpdateErrorKind::InstallLaunchFailed,
            format!("Failed to launch update helper: {err}"),
        )
    })?;

    Ok(script_path)
}

#[cfg(unix)]
unsafe fn libc_setsid() -> i32 {
    unsafe extern "C" {
        fn setsid() -> i32;
    }
    unsafe { setsid() }
}

/// Credential-free HTTPS client for checking, downloading, and staging Teabloom updates.
///
/// Built on workspace-existing `hyper` + `hyper-util` + `hyper-rustls` (`ring` + native OS roots)
/// with strict per-hop redirect host allowlist validation.
#[derive(Clone)]
pub struct UpdaterClient {
    http: Client<hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>, Empty<Bytes>>,
    policy: UrlPolicy,
    user_agent: String,
    manifest_timeout: Duration,
    download_idle_timeout: Duration,
}

impl UpdaterClient {
    pub fn new() -> Result<Self, UpdateError> {
        Self::with_policy(UrlPolicy::Production)
    }

    pub fn with_policy(policy: UrlPolicy) -> Result<Self, UpdateError> {
        // Ensure the workspace's ring CryptoProvider is installed idempotently before loading native roots.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();

        let builder = HttpsConnectorBuilder::new()
            .with_native_roots()
            .map_err(|err| {
                UpdateError::new(
                    UpdateErrorKind::Io,
                    format!("Failed to load system TLS root certificates: {err}"),
                )
            })?;

        let connector = match policy {
            UrlPolicy::Production => builder.https_only().enable_http1().enable_http2().build(),
            #[cfg(test)]
            UrlPolicy::LoopbackForTest => builder.https_or_http().enable_http1().build(),
        };

        let http = Client::builder(TokioExecutor::new()).build(connector);
        Ok(Self {
            http,
            policy,
            user_agent: format!("Teabloom/{}", current_app_version()),
            manifest_timeout: Duration::from_secs(MANIFEST_TIMEOUT_SECS),
            download_idle_timeout: Duration::from_secs(DOWNLOAD_IDLE_TIMEOUT_SECS),
        })
    }

    #[cfg(test)]
    pub fn with_timeouts(mut self, manifest_timeout: Duration, download_idle_timeout: Duration) -> Self {
        self.manifest_timeout = manifest_timeout;
        self.download_idle_timeout = download_idle_timeout;
        self
    }

    /// Execute a GET request following at most [`MAX_REDIRECTS`] hops, re-validating every URL
    /// against `self.policy` on every hop. Sends zero credentials or cookies.
    async fn get_following_allowed_redirects(
        &self,
        initial_url: &str,
        accept: &str,
        timeout: Duration,
    ) -> Result<hyper::Response<hyper::body::Incoming>, UpdateError> {
        let mut current = validate_update_url_with_policy(initial_url, self.policy)?;

        for _hop in 0..=MAX_REDIRECTS {
            let uri: Uri = current.as_str().parse().map_err(|_| {
                UpdateError::new(UpdateErrorKind::UntrustedUrl, "Malformed request URI")
            })?;

            let req = Request::get(uri)
                .header(
                    http::header::USER_AGENT,
                    HeaderValue::from_str(&self.user_agent)
                        .unwrap_or_else(|_| HeaderValue::from_static("Teabloom")),
                )
                .header(
                    http::header::ACCEPT,
                    HeaderValue::from_str(accept)
                        .unwrap_or_else(|_| HeaderValue::from_static("*/*")),
                )
                .body(Empty::<Bytes>::new())
                .map_err(|err| {
                    UpdateError::new(
                        UpdateErrorKind::Io,
                        format!("Failed to build HTTP request: {err}"),
                    )
                })?;

            let resp = tokio::time::timeout(timeout, self.http.request(req))
                .await
                .map_err(|_| UpdateError::new(UpdateErrorKind::Timeout, "Update request timed out"))?
                .map_err(classify_hyper_error)?;

            let status = resp.status();
            if status.is_redirection() {
                let loc = resp
                    .headers()
                    .get(http::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        UpdateError::new(
                            UpdateErrorKind::InvalidManifest,
                            "Redirect response missing Location header",
                        )
                    })?;
                let next_url = current.join(loc).map_err(|_| {
                    UpdateError::new(UpdateErrorKind::UntrustedUrl, "Invalid redirect Location URL")
                })?;
                current = validate_update_url_with_policy(next_url.as_str(), self.policy)?;
                continue;
            }

            if !status.is_success() {
                return Err(UpdateError::http_status(
                    status.as_u16(),
                    format!("Remote server returned HTTP {}", status.as_u16()),
                ));
            }

            return Ok(resp);
        }

        Err(UpdateError::new(
            UpdateErrorKind::InvalidManifest,
            "Too many HTTP redirects while fetching update",
        ))
    }

    /// Fetch and validate `release-manifest.json` from `manifest_url`.
    pub async fn fetch_manifest(
        &self,
        manifest_url: &str,
        requested_channel: UpdateChannel,
    ) -> Result<ReleaseManifest, UpdateError> {
        let resp = self
            .get_following_allowed_redirects(
                manifest_url,
                "application/json",
                self.manifest_timeout,
            )
            .await?;

        let mut body = resp.into_body();
        let mut bytes = Vec::with_capacity(2048);
        while let Some(frame_res) = tokio::time::timeout(self.manifest_timeout, body.frame())
            .await
            .map_err(|_| {
                UpdateError::new(UpdateErrorKind::Timeout, "Timed out reading release manifest")
            })?
        {
            let frame = frame_res.map_err(|err| {
                UpdateError::new(
                    UpdateErrorKind::OfflineOrDns,
                    format!("Network error reading release manifest: {err}"),
                )
            })?;
            if let Some(chunk) = frame.data_ref() {
                if bytes.len().saturating_add(chunk.len()) > MAX_MANIFEST_BYTES {
                    return Err(UpdateError::new(
                        UpdateErrorKind::InvalidManifest,
                        "Release manifest exceeded maximum allowed size",
                    ));
                }
                bytes.extend_from_slice(chunk);
            }
        }

        let manifest: ReleaseManifest = serde_json::from_slice(&bytes).map_err(|err| {
            UpdateError::new(
                UpdateErrorKind::InvalidManifest,
                format!("Failed to parse release-manifest.json: {err}"),
            )
        })?;
        validate_manifest(&manifest, requested_channel, self.policy)?;
        Ok(manifest)
    }

    /// Check for updates on `channel` comparing against `current_version`.
    pub async fn check_for_updates(
        &self,
        channel: UpdateChannel,
        current_version: &str,
    ) -> Result<UpdateAvailability, UpdateError> {
        self.check_for_updates_from_url(channel.default_manifest_url(), channel, current_version)
            .await
    }

    pub async fn check_for_updates_from_url(
        &self,
        manifest_url: &str,
        channel: UpdateChannel,
        current_version: &str,
    ) -> Result<UpdateAvailability, UpdateError> {
        let manifest = self.fetch_manifest(manifest_url, channel).await?;
        if is_remote_newer(current_version, &manifest.version, channel)? {
            Ok(UpdateAvailability::Available {
                current_version: current_version.to_string(),
                manifest: Box::new(manifest),
            })
        } else {
            Ok(UpdateAvailability::UpToDate {
                current_version: current_version.to_string(),
                latest_version: manifest.version,
            })
        }
    }

    /// Stream-download an asset to `<dest_dir>/<asset.name>`, supporting real-time progress and
    /// immediate cancellation, followed by mandatory SHA-256 verification.
    ///
    /// On ANY error (cancellation, network failure, size limit, or SHA-256 mismatch), all
    /// partial/temporary files are immediately deleted.
    pub async fn download_and_verify_asset<F>(
        &self,
        asset: &ReleaseAsset,
        dest_dir: &Path,
        cancel: Arc<AtomicBool>,
        mut on_progress: F,
    ) -> Result<PathBuf, UpdateError>
    where
        F: FnMut(DownloadProgress),
    {
        validate_safe_asset_filename(&asset.name)?;
        validate_update_url_with_policy(&asset.url, self.policy)?;
        if !is_valid_sha256_hex(&asset.sha256) {
            return Err(UpdateError::new(
                UpdateErrorKind::InvalidManifest,
                "Asset SHA-256 digest is invalid",
            ));
        }

        ensure_private_dir(dest_dir).map_err(|err| {
            UpdateError::new(
                UpdateErrorKind::Io,
                format!("Failed to create update download directory: {err}"),
            )
        })?;

        let part_path = dest_dir.join(format!("{}.part", asset.name));
        let final_path = dest_dir.join(&asset.name);
        let _ = fs::remove_file(&part_path);
        let _ = fs::remove_file(&final_path);

        let resp = self
            .get_following_allowed_redirects(
                &asset.url,
                "application/octet-stream",
                self.download_idle_timeout,
            )
            .await?;

        let total_bytes = resp
            .headers()
            .get(http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .or(Some(asset.size_bytes));

        let mut file = {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                opts.mode(0o600);
            }
            opts.open(&part_path).map_err(|err| {
                UpdateError::new(
                    UpdateErrorKind::Io,
                    format!("Failed to create temporary download file: {err}"),
                )
            })?
        };

        let mut body = resp.into_body();
        let mut received_bytes: u64 = 0;
        let mut hasher = Sha256::new();

        on_progress(DownloadProgress {
            received_bytes: 0,
            total_bytes,
        });

        let download_result: Result<(), UpdateError> = async {
            while let Some(frame_res) =
                tokio::time::timeout(self.download_idle_timeout, body.frame())
                    .await
                    .map_err(|_| {
                        UpdateError::new(
                            UpdateErrorKind::Timeout,
                            "Download timed out waiting for data",
                        )
                    })?
            {
                if cancel.load(Ordering::Relaxed) {
                    return Err(UpdateError::new(
                        UpdateErrorKind::Cancelled,
                        "Update download was cancelled",
                    ));
                }
                let frame = frame_res.map_err(|err| {
                    UpdateError::new(
                        UpdateErrorKind::OfflineOrDns,
                        format!("Network error during download: {err}"),
                    )
                })?;
                if let Some(chunk) = frame.data_ref() {
                    received_bytes = received_bytes.saturating_add(chunk.len() as u64);
                    if received_bytes > MAX_ASSET_BYTES {
                        return Err(UpdateError::new(
                            UpdateErrorKind::InvalidManifest,
                            "Downloaded archive exceeded maximum allowed size",
                        ));
                    }
                    file.write_all(chunk).map_err(|err| {
                        UpdateError::new(
                            UpdateErrorKind::Io,
                            format!("Failed writing download chunk: {err}"),
                        )
                    })?;
                    hasher.update(chunk);
                    on_progress(DownloadProgress {
                        received_bytes,
                        total_bytes,
                    });
                }
            }
            if cancel.load(Ordering::Relaxed) {
                return Err(UpdateError::new(
                    UpdateErrorKind::Cancelled,
                    "Update download was cancelled",
                ));
            }
            file.sync_all().map_err(|err| {
                UpdateError::new(
                    UpdateErrorKind::Io,
                    format!("Failed to flush downloaded file: {err}"),
                )
            })?;
            Ok(())
        }
        .await;

        drop(file);

        if let Err(err) = download_result {
            let _ = fs::remove_file(&part_path);
            return Err(err);
        }

        // Strict SHA-256 verification before allowing the file to be renamed or extracted.
        let digest = hasher.finalize();
        let mut actual_hex = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut actual_hex, "{byte:02x}");
        }
        let expected_lower = asset.sha256.trim().to_ascii_lowercase();
        if actual_hex != expected_lower {
            let _ = fs::remove_file(&part_path);
            return Err(UpdateError::new(
                UpdateErrorKind::ChecksumMismatch,
                format!(
                    "SHA-256 verification failed (expected {expected_lower}, got {actual_hex})"
                ),
            ));
        }

        fs::rename(&part_path, &final_path).map_err(|err| {
            let _ = fs::remove_file(&part_path);
            UpdateError::new(
                UpdateErrorKind::Io,
                format!("Failed to finalize verified update archive: {err}"),
            )
        })?;

        Ok(final_path)
    }

    /// Download, verify SHA-256, extract on macOS via `/usr/bin/ditto -x -k`, and validate the
    /// staged `Teabloom.app` bundle (`Info.plist` version + `teabloom` + `teabloom-mcp`).
    pub async fn download_and_stage_macos_update<F>(
        &self,
        manifest: &ReleaseManifest,
        updates_cache_dir: &Path,
        cancel: Arc<AtomicBool>,
        on_progress: F,
    ) -> Result<StagedUpdate, UpdateError>
    where
        F: FnMut(DownloadProgress),
    {
        let asset = manifest.assets.macos_arm64.as_ref().ok_or_else(|| {
            UpdateError::new(
                UpdateErrorKind::InvalidManifest,
                "Release manifest has no macOS arm64 asset",
            )
        })?;
        validate_safe_asset_filename_with_ext(&asset.name, ".zip")?;

        let version_dir = updates_cache_dir.join(sanitize_version_dir_name(&manifest.version));
        let _ = fs::remove_dir_all(&version_dir);

        let zip_path = match self
            .download_and_verify_asset(asset, &version_dir, cancel.clone(), on_progress)
            .await
        {
            Ok(p) => p,
            Err(err) => {
                let _ = fs::remove_dir_all(&version_dir);
                return Err(err);
            }
        };

        // Re-verify from disk before extraction for defense in depth.
        if let Err(err) = verify_file_sha256(&zip_path, &asset.sha256) {
            let _ = fs::remove_dir_all(&version_dir);
            return Err(err);
        }

        let staged_root = version_dir.join("staged");
        if let Err(err) = extract_macos_zip_archive(&zip_path, &staged_root).await {
            let _ = fs::remove_dir_all(&version_dir);
            return Err(err);
        }

        let staged_app = staged_root.join("Teabloom.app");
        if let Err(err) = validate_staged_app_bundle(&staged_app, &manifest.version) {
            let _ = fs::remove_dir_all(&version_dir);
            return Err(err);
        }

        // Remove the zip archive once staged & validated to keep cache footprint small.
        let _ = fs::remove_file(&zip_path);

        Ok(StagedUpdate {
            version: manifest.version.clone(),
            staged_app_path: staged_app,
            manifest: manifest.clone(),
        })
    }
}

async fn extract_macos_zip_archive(zip_path: &Path, dest_dir: &Path) -> Result<(), UpdateError> {
    let zip = zip_path.to_path_buf();
    let dest = dest_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        ensure_private_dir(&dest).map_err(|err| {
            UpdateError::new(
                UpdateErrorKind::ArchiveExtractionFailed,
                format!("Failed to create extraction directory: {err}"),
            )
        })?;
        let status = std::process::Command::new("/usr/bin/ditto")
            .arg("-x")
            .arg("-k")
            .arg(&zip)
            .arg(&dest)
            .status()
            .map_err(|err| {
                UpdateError::new(
                    UpdateErrorKind::ArchiveExtractionFailed,
                    format!("Failed to invoke /usr/bin/ditto: {err}"),
                )
            })?;
        if !status.success() {
            return Err(UpdateError::new(
                UpdateErrorKind::ArchiveExtractionFailed,
                format!(
                    "/usr/bin/ditto failed to extract update archive (exit {:?})",
                    status.code()
                ),
            ));
        }
        Ok(())
    })
    .await
    .map_err(|err| {
        UpdateError::new(
            UpdateErrorKind::ArchiveExtractionFailed,
            format!("Archive extraction task failed: {err}"),
        )
    })?
}

fn sanitize_version_dir_name(version: &str) -> String {
    version
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn classify_hyper_error(err: hyper_util::client::legacy::Error) -> UpdateError {
    if err.is_connect() {
        return UpdateError::new(
            UpdateErrorKind::OfflineOrDns,
            "Unable to connect to GitHub (offline or DNS error)",
        );
    }
    UpdateError::new(
        UpdateErrorKind::OfflineOrDns,
        format!("Network request failed: {err}"),
    )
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

/// Format a byte count into a concise human-readable label (`1.4 MB`, `512 KB`).
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= MIB {
        format!("{:.1} MB", bytes as f64 / MIB)
    } else if bytes as f64 >= KIB {
        format!("{:.0} KB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "teabloom_updater_test_{label}_{}_{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    fn create_fake_app_bundle(
        app_dir: &Path,
        version: &str,
        include_mcp: bool,
        executable_bins: bool,
    ) {
        let macos = app_dir.join("Contents").join("MacOS");
        fs::create_dir_all(&macos).expect("create Contents/MacOS");
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>Teabloom</string>
    <key>CFBundleShortVersionString</key>
    <string>{version}</string>
    <key>CFBundleVersion</key>
    <string>{version}</string>
</dict>
</plist>
"#
        );
        fs::write(app_dir.join("Contents").join("Info.plist"), plist).expect("write plist");
        let app_bin = macos.join("teabloom");
        fs::write(&app_bin, format!("#!/bin/sh\necho teabloom-{version}\n")).expect("write app");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = if executable_bins { 0o755 } else { 0o644 };
            fs::set_permissions(&app_bin, fs::Permissions::from_mode(mode)).unwrap();
        }
        if include_mcp {
            let mcp_bin = macos.join("teabloom-mcp");
            fs::write(&mcp_bin, format!("#!/bin/sh\necho teabloom-mcp-{version}\n"))
                .expect("write mcp");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = if executable_bins { 0o755 } else { 0o644 };
                fs::set_permissions(&mcp_bin, fs::Permissions::from_mode(mode)).unwrap();
            }
        }
    }

    #[test]
    fn url_whitelist_enforces_https_and_exact_github_hosts() {
        // Trusted hosts pass.
        assert!(validate_update_url(
            "https://github.com/FinleyGe/teabloom/releases/latest/download/release-manifest.json"
        )
        .is_ok());
        assert!(validate_update_url(
            "https://objects.githubusercontent.com/github-production-release-asset/1234"
        )
        .is_ok());
        assert!(validate_update_url(
            "https://release-assets.githubusercontent.com/github-production-release-asset/1234"
        )
        .is_ok());

        // Untrusted / insecure URLs rejected.
        for bad in [
            "http://github.com/FinleyGe/teabloom/releases/latest",
            "https://evil.example.com/release-manifest.json",
            "https://github.com.evil.com/release-manifest.json",
            "https://evil-github.com/release-manifest.json",
            "https://user:pass@github.com/FinleyGe/teabloom",
            "file:///etc/passwd",
            "not a url",
        ] {
            let err = validate_update_url(bad).expect_err(&format!("must reject {bad}"));
            assert_eq!(err.kind, UpdateErrorKind::UntrustedUrl);
        }
    }

    #[test]
    fn semver_comparison_supports_stable_and_nightly_without_loops() {
        // Stable upgrades and anti-downgrade / anti-loop.
        assert!(is_remote_newer("0.1.0", "0.2.0", UpdateChannel::Stable).unwrap());
        assert!(is_remote_newer("v0.1.0", "v0.1.1", UpdateChannel::Stable).unwrap());
        assert!(!is_remote_newer("0.1.0", "0.1.0", UpdateChannel::Stable).unwrap());
        assert!(!is_remote_newer("0.2.0", "0.1.0", UpdateChannel::Stable).unwrap());
        // Stable channel rejects prereleases even if SemVer-higher.
        assert!(
            !is_remote_newer("0.1.0", "0.1.1-nightly.20261215.1", UpdateChannel::Stable).unwrap()
        );

        // Nightly channel: stable -> nightly -> newer nightly -> next stable.
        assert!(
            is_remote_newer("0.1.0", "0.1.1-nightly.20261215.1", UpdateChannel::Nightly).unwrap()
        );
        assert!(
            !is_remote_newer(
                "0.1.1-nightly.20261215.1",
                "0.1.1-nightly.20261215.1",
                UpdateChannel::Nightly
            )
            .unwrap()
        );
        assert!(
            is_remote_newer(
                "0.1.1-nightly.20261215.1",
                "0.1.1-nightly.20261216.2",
                UpdateChannel::Nightly
            )
            .unwrap()
        );
        assert!(
            is_remote_newer("0.1.1-nightly.20261216.2", "0.1.1", UpdateChannel::Stable).unwrap()
        );
    }

    #[test]
    fn startup_auto_check_respects_toggle_and_24h_throttle() {
        let now = DateTime::parse_from_rfc3339("2026-12-15T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert!(!should_auto_check(false, None, now));
        assert!(should_auto_check(true, None, now));
        assert!(should_auto_check(true, Some("not-a-timestamp"), now));
        // 23 hours ago -> throttled.
        assert!(!should_auto_check(
            true,
            Some("2026-12-14T13:00:00Z"),
            now
        ));
        // Exactly 24 hours ago -> allowed.
        assert!(should_auto_check(true, Some("2026-12-14T12:00:00Z"), now));
    }

    #[test]
    fn capability_detection_guards_platform_bundle_translocation_and_permissions() {
        // Non-macOS / non-arm64 rejected.
        assert!(matches!(
            detect_install_capability(Path::new("/usr/bin/teabloom"), "linux", "x86_64"),
            RuntimeInstallCapability::UnsupportedPlatform { .. }
        ));
        assert!(matches!(
            detect_install_capability(
                Path::new("/Applications/Teabloom.app/Contents/MacOS/teabloom"),
                "macos",
                "x86_64"
            ),
            RuntimeInstallCapability::UnsupportedPlatform { .. }
        ));

        // Dev cargo run binary rejected.
        assert!(matches!(
            detect_install_capability(
                Path::new("/Users/dev/teabloom/target/debug/teabloom"),
                "macos",
                "aarch64"
            ),
            RuntimeInstallCapability::NotAppBundle { .. }
        ));

        // App Translocation rejected.
        assert!(matches!(
            detect_install_capability(
                Path::new("/private/var/folders/xx/AppTranslocation/ABC/d/Teabloom.app/Contents/MacOS/teabloom"),
                "macos",
                "aarch64"
            ),
            RuntimeInstallCapability::AppTranslocation { .. }
        ));

        // Writable bundle passes.
        let dir = unique_temp_dir("cap_writable");
        let exe = dir
            .join("Teabloom.app")
            .join("Contents")
            .join("MacOS")
            .join("teabloom");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"").unwrap();
        let cap = detect_install_capability(&exe, "macos", "aarch64");
        assert!(matches!(cap, RuntimeInstallCapability::Supported { .. }));

        // Read-only parent directory fails preflight cleanly (skipped if running as root).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let ro_dir = unique_temp_dir("cap_readonly");
            let ro_exe = ro_dir
                .join("Teabloom.app")
                .join("Contents")
                .join("MacOS")
                .join("teabloom");
            fs::create_dir_all(ro_exe.parent().unwrap()).unwrap();
            fs::write(&ro_exe, b"").unwrap();
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();
            // Only assert when probe actually fails (non-root user).
            if probe_directory_writable(&ro_dir).is_err() {
                let ro_cap = detect_install_capability(&ro_exe, "macos", "aarch64");
                assert!(matches!(
                    ro_cap,
                    RuntimeInstallCapability::NotWritable { .. }
                ));
            }
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755)).unwrap();
            let _ = fs::remove_dir_all(&ro_dir);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn staged_app_bundle_validation_checks_bins_and_plist_version() {
        let dir = unique_temp_dir("staged_validate");

        let valid = dir.join("valid").join("Teabloom.app");
        create_fake_app_bundle(&valid, "0.2.0", true, true);
        assert!(validate_staged_app_bundle(&valid, "0.2.0").is_ok());

        // Mismatched version rejected.
        let err = validate_staged_app_bundle(&valid, "0.3.0").unwrap_err();
        assert_eq!(err.kind, UpdateErrorKind::InvalidAppBundle);

        // Missing teabloom-mcp rejected.
        let no_mcp = dir.join("no_mcp").join("Teabloom.app");
        create_fake_app_bundle(&no_mcp, "0.2.0", false, true);
        let err = validate_staged_app_bundle(&no_mcp, "0.2.0").unwrap_err();
        assert_eq!(err.kind, UpdateErrorKind::InvalidAppBundle);

        // Non-executable binary rejected on Unix.
        #[cfg(unix)]
        {
            let non_exec = dir.join("non_exec").join("Teabloom.app");
            create_fake_app_bundle(&non_exec, "0.2.0", true, false);
            let err = validate_staged_app_bundle(&non_exec, "0.2.0").unwrap_err();
            assert_eq!(err.kind, UpdateErrorKind::InvalidAppBundle);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn swap_script_performs_atomic_swap_rollback_and_cleanup() {
        let dir = unique_temp_dir("swap_script");
        let target_app = dir.join("Teabloom.app");
        let staged_app = dir.join("staged").join("Teabloom.app");
        let backup_app = dir.join("Teabloom.app.bak-12345");
        let script_path = dir.join("apply.sh");

        // 1) Happy path: old v0.1.0 swapped to v0.2.0 (both teabloom & teabloom-mcp updated).
        create_fake_app_bundle(&target_app, "0.1.0", true, true);
        create_fake_app_bundle(&staged_app, "0.2.0", true, true);

        let script = generate_swap_script(&SwapScriptConfig {
            old_pid: 999_999_999, // non-existent PID -> immediate swap
            target_app: target_app.clone(),
            staged_app: staged_app.clone(),
            backup_app: backup_app.clone(),
            wait_timeout_secs: 2,
        });
        fs::write(&script_path, script).unwrap();
        let status = Command::new("/bin/sh")
            .arg(&script_path)
            .env("TEABLOOM_UPDATER_NO_RELAUNCH", "1")
            .status()
            .expect("run swap script");
        assert!(status.success(), "swap script should succeed");
        assert!(validate_staged_app_bundle(&target_app, "0.2.0").is_ok());
        assert!(backup_app.is_dir(), "backup should exist until relaunch cleanup");

        // Cleanup removes .bak-* sibling and stale cache dir.
        let cache_dir = dir.join("cache_updates");
        fs::create_dir_all(cache_dir.join("0.2.0")).unwrap();
        cleanup_stale_update_artifacts(Some(&target_app), &cache_dir);
        assert!(!backup_app.exists(), "backup should be cleaned up");
        assert!(
            fs::read_dir(&cache_dir).unwrap().next().is_none(),
            "stale updates cache should be emptied"
        );

        // 2) Rollback path A: staged app missing -> mv fails -> backup restored as Teabloom.app.
        let missing_staged = dir.join("does_not_exist").join("Teabloom.app");
        let rollback_backup = dir.join("Teabloom.app.bak-rb1");
        let script_rb1 = dir.join("apply_rb1.sh");
        fs::write(
            &script_rb1,
            generate_swap_script(&SwapScriptConfig {
                old_pid: 999_999_999,
                target_app: target_app.clone(),
                staged_app: missing_staged,
                backup_app: rollback_backup.clone(),
                wait_timeout_secs: 2,
            }),
        )
        .unwrap();
        let status = Command::new("/bin/sh")
            .arg(&script_rb1)
            .env("TEABLOOM_UPDATER_NO_RELAUNCH", "1")
            .status()
            .expect("run rollback script 1");
        assert!(!status.success(), "missing staged bundle must fail");
        assert!(
            validate_staged_app_bundle(&target_app, "0.2.0").is_ok(),
            "original v0.2.0 must be restored after failed mv"
        );
        assert!(!rollback_backup.exists());

        // 3) Rollback path B: staged app missing teabloom-mcp -> post-swap check rolls back.
        let broken_staged = dir.join("broken").join("Teabloom.app");
        create_fake_app_bundle(&broken_staged, "0.3.0", false, true);
        let rollback_backup2 = dir.join("Teabloom.app.bak-rb2");
        let script_rb2 = dir.join("apply_rb2.sh");
        fs::write(
            &script_rb2,
            generate_swap_script(&SwapScriptConfig {
                old_pid: 999_999_999,
                target_app: target_app.clone(),
                staged_app: broken_staged,
                backup_app: rollback_backup2.clone(),
                wait_timeout_secs: 2,
            }),
        )
        .unwrap();
        let status = Command::new("/bin/sh")
            .arg(&script_rb2)
            .env("TEABLOOM_UPDATER_NO_RELAUNCH", "1")
            .status()
            .expect("run rollback script 2");
        assert!(!status.success(), "incomplete staged bundle must fail");
        assert!(
            validate_staged_app_bundle(&target_app, "0.2.0").is_ok(),
            "original v0.2.0 must be restored after post-swap check failure"
        );
        assert!(!rollback_backup2.exists());

        // 3b) Rollback path C: cross-volume mv fails mid-copy leaving a partial $TARGET_APP dir ->
        // script must remove the partial target before restoring backup so backup is NOT nested
        // inside $TARGET_APP/<backup_name>.
        let partial_staged = dir.join("partial_staged").join("Teabloom.app");
        create_fake_app_bundle(&partial_staged, "0.3.1", true, true);
        let rollback_backup3 = dir.join("Teabloom.app.bak-rb3");
        let script_rb3 = dir.join("apply_rb3.sh");
        let fake_bin = dir.join("fake_bin");
        fs::create_dir_all(&fake_bin).unwrap();
        let real_mv = if Path::new("/bin/mv").is_file() {
            "/bin/mv"
        } else {
            "/usr/bin/mv"
        };
        let fake_mv = fake_bin.join("mv");
        let mv_count_file = dir.join("mv_call_count");
        fs::write(
            &fake_mv,
            format!(
                r#"#!/bin/sh
set -eu
COUNT_FILE={count_file}
count=0
if [ -f "$COUNT_FILE" ]; then
    count=$(cat "$COUNT_FILE")
fi
count=$((count + 1))
echo "$count" > "$COUNT_FILE"
if [ "$count" -eq 2 ]; then
    # Simulate cross-volume copy failing after creating a partial destination directory.
    mkdir -p "$2/Contents/MacOS"
    echo "corrupted-partial" > "$2/Contents/MacOS/teabloom"
    exit 1
fi
exec {real_mv} "$@"
"#,
                count_file = shell_single_quote(&mv_count_file.to_string_lossy()),
                real_mv = shell_single_quote(real_mv),
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&fake_mv, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(
            &script_rb3,
            generate_swap_script(&SwapScriptConfig {
                old_pid: 999_999_999,
                target_app: target_app.clone(),
                staged_app: partial_staged,
                backup_app: rollback_backup3.clone(),
                wait_timeout_secs: 2,
            }),
        )
        .unwrap();
        let orig_path = std::env::var("PATH").unwrap_or_default();
        let custom_path = format!("{}:{orig_path}", fake_bin.display());
        let status = Command::new("/bin/sh")
            .arg(&script_rb3)
            .env("PATH", custom_path)
            .env("TEABLOOM_UPDATER_NO_RELAUNCH", "1")
            .status()
            .expect("run rollback script 3");
        assert!(!status.success(), "simulated cross-volume mv failure must exit non-zero");
        assert!(
            validate_staged_app_bundle(&target_app, "0.2.0").is_ok(),
            "original v0.2.0 must be cleanly restored at target_app after partial mv failure"
        );
        assert!(
            !target_app.join("Teabloom.app.bak-rb3").exists(),
            "backup must NOT be nested inside residual target_app directory"
        );
        assert!(!rollback_backup3.exists());

        // 4) Timeout abort path: live PID still running -> script aborts without touching target.
        let staged_v4 = dir.join("v4").join("Teabloom.app");
        create_fake_app_bundle(&staged_v4, "0.4.0", true, true);
        let timeout_backup = dir.join("Teabloom.app.bak-timeout");
        let script_timeout = dir.join("apply_timeout.sh");
        fs::write(
            &script_timeout,
            generate_swap_script(&SwapScriptConfig {
                old_pid: std::process::id(), // currently alive!
                target_app: target_app.clone(),
                staged_app: staged_v4.clone(),
                backup_app: timeout_backup.clone(),
                wait_timeout_secs: 1,
            }),
        )
        .unwrap();
        let status = Command::new("/bin/sh")
            .arg(&script_timeout)
            .env("TEABLOOM_UPDATER_NO_RELAUNCH", "1")
            .status()
            .expect("run timeout script");
        assert!(!status.success(), "still-alive PID must abort swap");
        assert!(validate_staged_app_bundle(&target_app, "0.2.0").is_ok());
        assert!(!timeout_backup.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    async fn spawn_mock_http_server(
        handler: impl Fn(String) -> Vec<u8> + Send + Sync + 'static,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let h = handler.clone();
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 4096];
                    if let Ok(n) = sock.read(&mut req_buf).await
                        && n > 0
                    {
                        let req = String::from_utf8_lossy(&req_buf[..n]).to_string();
                        let resp = h(req);
                        let _ = sock.write_all(&resp).await;
                        let _ = sock.shutdown().await;
                    }
                });
            }
        });
        format!("http://{}", addr)
    }

    fn sha256_hex(data: &[u8]) -> String {
        let digest = Sha256::digest(data);
        let mut s = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    }

    #[tokio::test]
    async fn download_verifies_sha256_supports_cancel_and_rejects_tampering() {
        let payload = b"teabloom-fake-zip-archive-payload-for-sha256-testing-1234567890".to_vec();
        let valid_sha = sha256_hex(&payload);
        let payload_srv = payload.clone();

        let base = spawn_mock_http_server(move |req| {
            let first_line = req.lines().next().unwrap_or("");
            if first_line.contains("GET /manifest.json") {
                let body = serde_json::json!({
                    "schema_version": 1,
                    "version": "0.2.0",
                    "tag": "v0.2.0",
                    "channel": "stable",
                    "published_at": "2026-12-15T00:00:00Z",
                    "min_macos": "13.0",
                    "release_url": "http://127.0.0.1/releases/v0.2.0",
                    "notes_summary": "Auto updater & release workflow",
                    "assets": {
                        "macos_arm64": {
                            "name": "Teabloom-v0.2.0-macos-arm64.zip",
                            "url": "http://127.0.0.1/asset.zip",
                            "sha256": valid_sha,
                            "size_bytes": payload_srv.len()
                        }
                    }
                })
                .to_string();
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .into_bytes()
            } else if first_line.contains("GET /asset.zip") {
                let mut resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload_srv.len()
                )
                .into_bytes();
                resp.extend_from_slice(&payload_srv);
                resp
            } else if first_line.contains("GET /rate-limit") {
                b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec()
            } else if first_line.contains("GET /evil-redirect") {
                b"HTTP/1.1 302 Found\r\nLocation: https://evil.example.com/payload.zip\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec()
            } else {
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            }
        })
        .await;

        let client = UpdaterClient::with_policy(UrlPolicy::LoopbackForTest).unwrap();

        // 1) Manifest check detects newer release.
        let avail = client
            .check_for_updates_from_url(
                &format!("{base}/manifest.json"),
                UpdateChannel::Stable,
                "0.1.0",
            )
            .await
            .expect("fetch manifest");
        assert!(matches!(avail, UpdateAvailability::Available { .. }));

        // 2) Rate-limited 429 maps cleanly to UpdateErrorKind::RateLimited.
        let err = client
            .fetch_manifest(&format!("{base}/rate-limit"), UpdateChannel::Stable)
            .await
            .unwrap_err();
        assert_eq!(err.kind, UpdateErrorKind::RateLimited);
        assert_eq!(err.status_code, Some(429));

        // 3) Redirect to non-whitelisted host is blocked immediately.
        let err = client
            .fetch_manifest(&format!("{base}/evil-redirect"), UpdateChannel::Stable)
            .await
            .unwrap_err();
        assert_eq!(err.kind, UpdateErrorKind::UntrustedUrl);

        // 4) Valid download passes SHA-256 and reports progress.
        let dir = unique_temp_dir("dl_ok");
        let asset_ok = ReleaseAsset {
            name: "Teabloom-v0.2.0-macos-arm64.zip".to_string(),
            url: format!("{base}/asset.zip"),
            sha256: sha256_hex(&payload),
            size_bytes: payload.len() as u64,
        };
        let mut progress_events = Vec::new();
        let path = client
            .download_and_verify_asset(&asset_ok, &dir, Arc::new(AtomicBool::new(false)), |p| {
                progress_events.push(p);
            })
            .await
            .expect("valid download");
        assert!(path.is_file());
        assert_eq!(
            progress_events.last().unwrap().received_bytes,
            payload.len() as u64
        );

        // 5) Tampered SHA-256 fails AND cleans up all temp/final files (AC-3).
        let dir_bad = unique_temp_dir("dl_tampered");
        let asset_bad = ReleaseAsset {
            name: "Teabloom-v0.2.0-macos-arm64.zip".to_string(),
            url: format!("{base}/asset.zip"),
            sha256: "0".repeat(64),
            size_bytes: payload.len() as u64,
        };
        let err = client
            .download_and_verify_asset(&asset_bad, &dir_bad, Arc::new(AtomicBool::new(false)), |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.kind, UpdateErrorKind::ChecksumMismatch);
        assert!(
            fs::read_dir(&dir_bad).unwrap().next().is_none(),
            "tampered download must delete partial files"
        );

        // 6) Cancelled download aborts AND deletes .part file (AC-3).
        let dir_cancel = unique_temp_dir("dl_cancel");
        let err = client
            .download_and_verify_asset(&asset_ok, &dir_cancel, Arc::new(AtomicBool::new(true)), |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.kind, UpdateErrorKind::Cancelled);
        assert!(
            fs::read_dir(&dir_cancel).unwrap().next().is_none(),
            "cancelled download must delete partial files"
        );

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir_bad);
        let _ = fs::remove_dir_all(&dir_cancel);
    }

    #[test]
    fn manifest_supports_dual_platform_assets_and_legacy_compatibility() {
        let macos_sha = "a".repeat(64);
        let linux_sha = "b".repeat(64);

        // 1) Dual-platform manifest (macos_arm64 .zip + linux_x86_64 .tar.gz) parses and validates.
        let dual_json = serde_json::json!({
            "schema_version": 1,
            "version": "0.2.0",
            "tag": "v0.2.0",
            "channel": "stable",
            "published_at": "2026-12-15T00:00:00Z",
            "min_macos": "13.0",
            "release_url": "https://github.com/FinleyGe/teabloom/releases/tag/v0.2.0",
            "notes_summary": "Dual-platform release",
            "assets": {
                "macos_arm64": {
                    "name": "Teabloom-v0.2.0-macos-arm64.zip",
                    "url": "https://github.com/FinleyGe/teabloom/releases/download/v0.2.0/Teabloom-v0.2.0-macos-arm64.zip",
                    "sha256": macos_sha,
                    "size_bytes": 12_345_678
                },
                "linux_x86_64": {
                    "name": "Teabloom-v0.2.0-linux-x86_64.tar.gz",
                    "url": "https://github.com/FinleyGe/teabloom/releases/download/v0.2.0/Teabloom-v0.2.0-linux-x86_64.tar.gz",
                    "sha256": linux_sha,
                    "size_bytes": 11_223_344
                }
            }
        });
        let dual: ReleaseManifest =
            serde_json::from_value(dual_json).expect("deserialize dual-platform manifest");
        assert!(validate_manifest(&dual, UpdateChannel::Stable, UrlPolicy::Production).is_ok());
        assert_eq!(
            dual.assets.for_platform("macos", "aarch64").map(|a| a.name.as_str()),
            Some("Teabloom-v0.2.0-macos-arm64.zip")
        );
        assert_eq!(
            dual.assets.for_platform("linux", "x86_64").map(|a| a.name.as_str()),
            Some("Teabloom-v0.2.0-linux-x86_64.tar.gz")
        );
        assert!(dual.assets.for_platform("linux", "aarch64").is_none());

        // 2) Legacy manifest without linux_x86_64 remains completely compatible.
        let legacy_json = serde_json::json!({
            "schema_version": 1,
            "version": "0.1.1-nightly.20261215.10",
            "tag": "nightly",
            "channel": "nightly",
            "published_at": "2026-12-15T00:00:00Z",
            "min_macos": "13.0",
            "release_url": "https://github.com/FinleyGe/teabloom/releases/tag/nightly",
            "notes_summary": "Legacy macOS-only manifest",
            "assets": {
                "macos_arm64": {
                    "name": "Teabloom-v0.1.1-nightly.20261215.10-macos-arm64.zip",
                    "url": "https://github.com/FinleyGe/teabloom/releases/download/nightly/Teabloom-v0.1.1-nightly.20261215.10-macos-arm64.zip",
                    "sha256": macos_sha,
                    "size_bytes": 10_000_000
                }
            }
        });
        let legacy: ReleaseManifest =
            serde_json::from_value(legacy_json).expect("deserialize legacy manifest");
        assert!(legacy.assets.linux_x86_64.is_none());
        assert!(validate_manifest(&legacy, UpdateChannel::Nightly, UrlPolicy::Production).is_ok());
    }

    #[test]
    fn manifest_validation_enforces_linux_and_macos_asset_security_rules() {
        let valid_sha = "c".repeat(64);
        let base_manifest = || ReleaseManifest {
            schema_version: 1,
            version: "0.2.0".to_string(),
            tag: "v0.2.0".to_string(),
            channel: UpdateChannel::Stable,
            published_at: "2026-12-15T00:00:00Z".to_string(),
            min_macos: "13.0".to_string(),
            release_url: "https://github.com/FinleyGe/teabloom/releases/tag/v0.2.0".to_string(),
            notes_summary: "Security validation test".to_string(),
            assets: ReleaseAssets {
                macos_arm64: Some(ReleaseAsset {
                    name: "Teabloom-v0.2.0-macos-arm64.zip".to_string(),
                    url: "https://github.com/FinleyGe/teabloom/releases/download/v0.2.0/Teabloom-v0.2.0-macos-arm64.zip".to_string(),
                    sha256: valid_sha.clone(),
                    size_bytes: 1024,
                }),
                linux_x86_64: Some(ReleaseAsset {
                    name: "Teabloom-v0.2.0-linux-x86_64.tar.gz".to_string(),
                    url: "https://github.com/FinleyGe/teabloom/releases/download/v0.2.0/Teabloom-v0.2.0-linux-x86_64.tar.gz".to_string(),
                    sha256: valid_sha.clone(),
                    size_bytes: 2048,
                }),
            },
        };

        assert!(
            validate_manifest(&base_manifest(), UpdateChannel::Stable, UrlPolicy::Production)
                .is_ok()
        );

        // Invalid Linux filenames: wrong extension, path traversal, hidden/bare suffix.
        for bad_name in [
            "Teabloom-v0.2.0-linux-x86_64.zip",
            "Teabloom-v0.2.0-linux-x86_64.deb",
            "Teabloom-v0.2.0-linux-x86_64.sh",
            ".tar.gz",
            ".hidden.tar.gz",
            "../Teabloom-v0.2.0-linux-x86_64.tar.gz",
            "sub/Teabloom-v0.2.0-linux-x86_64.tar.gz",
            "sub\\Teabloom-v0.2.0-linux-x86_64.tar.gz",
            "Teabloom..v0.2.0.tar.gz",
            "Teabloom\0.tar.gz",
        ] {
            let mut m = base_manifest();
            m.assets.linux_x86_64.as_mut().unwrap().name = bad_name.to_string();
            let err = validate_manifest(&m, UpdateChannel::Stable, UrlPolicy::Production)
                .expect_err(&format!("must reject linux asset name `{bad_name}`"));
            assert_eq!(err.kind, UpdateErrorKind::InvalidManifest);
        }

        // macOS asset with .tar.gz must also be rejected (strict per-platform extension).
        {
            let mut m = base_manifest();
            m.assets.macos_arm64.as_mut().unwrap().name =
                "Teabloom-v0.2.0-macos-arm64.tar.gz".to_string();
            let err = validate_manifest(&m, UpdateChannel::Stable, UrlPolicy::Production)
                .expect_err("must reject .tar.gz for macos_arm64");
            assert_eq!(err.kind, UpdateErrorKind::InvalidManifest);
        }

        // Untrusted / non-HTTPS Linux asset URL rejected.
        for bad_url in [
            "http://github.com/FinleyGe/teabloom/releases/download/v0.2.0/Teabloom.tar.gz",
            "https://evil.example.com/Teabloom-v0.2.0-linux-x86_64.tar.gz",
        ] {
            let mut m = base_manifest();
            m.assets.linux_x86_64.as_mut().unwrap().url = bad_url.to_string();
            let err = validate_manifest(&m, UpdateChannel::Stable, UrlPolicy::Production)
                .expect_err(&format!("must reject linux url `{bad_url}`"));
            assert_eq!(err.kind, UpdateErrorKind::UntrustedUrl);
        }

        // Invalid SHA-256 rejected.
        for bad_sha in ["deadbeef", &"z".repeat(64), ""] {
            let mut m = base_manifest();
            m.assets.linux_x86_64.as_mut().unwrap().sha256 = bad_sha.to_string();
            let err = validate_manifest(&m, UpdateChannel::Stable, UrlPolicy::Production)
                .expect_err(&format!("must reject sha `{bad_sha}`"));
            assert_eq!(err.kind, UpdateErrorKind::InvalidManifest);
        }

        // Out-of-bounds size rejected.
        for bad_size in [0, MAX_ASSET_BYTES + 1] {
            let mut m = base_manifest();
            m.assets.linux_x86_64.as_mut().unwrap().size_bytes = bad_size;
            let err = validate_manifest(&m, UpdateChannel::Stable, UrlPolicy::Production)
                .expect_err(&format!("must reject size {bad_size}"));
            assert_eq!(err.kind, UpdateErrorKind::InvalidManifest);
        }
    }
}
