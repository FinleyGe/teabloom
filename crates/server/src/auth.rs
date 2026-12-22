//! Lightweight single-admin authentication, session cookies, CSRF protection,
//! login rate limiting, and personal access token (PAT) management for `teabloom-server`.
//!
//! Security invariants:
//! - Fail-closed on non-loopback binds: refusing startup when binding outside loopback without
//!   configured credentials.
//! - Passwords are verified via Argon2id on a blocking thread pool (`spawn_blocking`).
//! - Session tokens and PATs are never stored in plaintext (only SHA-256 digests) and never logged.
//! - Constant-time comparisons (`subtle::ConstantTimeEq`) are used for token/hash/CSRF checks.
//! - Cookie-authenticated state-changing requests (`POST`, `PUT`, `PATCH`, `DELETE`) enforce
//!   CSRF verification (`Sec-Fetch-Site`, `Origin`/`Host`, and `X-CSRF-Token` / custom header).

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use axum::Json;
use axum::body::Body;
use axum::extract::{ConnectInfo, Extension, Path as AxumPath, Request, State};
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use teabloom_core::protocol::HEADER_REQUEST_ID;
use teabloom_core::{ApiError, ApiErrorCode};

/// Cookie name for server-revocable admin sessions.
pub const SESSION_COOKIE_NAME: &str = "teabloom_session";

/// Header name for explicit CSRF token verification.
pub const HEADER_CSRF_TOKEN: &str = "x-csrf-token";

/// Prefix for user-managed Personal Access Tokens.
pub const PAT_PREFIX: &str = "tb_pat_";

/// Default session lifetime (7 days).
pub const DEFAULT_SESSION_TTL_SECS: u64 = 7 * 24 * 60 * 60;

/// Default login rate-limit window (5 minutes).
pub const DEFAULT_LOGIN_RATE_WINDOW_SECS: u64 = 300;

/// Default maximum failed login attempts per client IP per window.
pub const DEFAULT_LOGIN_MAX_FAILURES: usize = 10;

/// Environment variable for Argon2id PHC admin password hash.
pub const ENV_ADMIN_PASSWORD_HASH: &str = "TEABLOOM_ADMIN_PASSWORD_HASH";

/// Environment variable for plaintext admin password (hashed to Argon2id at startup).
pub const ENV_ADMIN_PASSWORD: &str = "TEABLOOM_ADMIN_PASSWORD";

/// Environment variable for optional static MCP/API Bearer token.
pub const ENV_MCP_TOKEN: &str = "TEABLOOM_MCP_TOKEN";

/// Environment variable for optional auth TOML config file path.
pub const ENV_AUTH_CONFIG: &str = "TEABLOOM_AUTH_CONFIG";

/// Environment variable for PAT state file path.
pub const ENV_AUTH_STATE_PATH: &str = "TEABLOOM_AUTH_STATE_PATH";

/// Environment variable to explicitly force/disable `Secure` cookie flag (`true` / `false`).
pub const ENV_SECURE_COOKIES: &str = "TEABLOOM_SECURE_COOKIES";

static STATE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

// ===========================================================================
// Password Hashing & Crypto Helpers
// ===========================================================================

/// Hash a plaintext password with Argon2id (RFC 9106 recommended defaults) and a 128-bit random salt.
pub fn hash_password_argon2id(password: &str) -> Result<String, String> {
    if password.is_empty() {
        return Err("password must not be empty".to_string());
    }
    let mut salt_bytes = [0u8; 16];
    getrandom::getrandom(&mut salt_bytes)
        .map_err(|e| format!("failed to generate cryptographic salt: {e}"))?;
    let salt = SaltString::encode_b64(&salt_bytes)
        .map_err(|e| format!("failed to encode salt: {e}"))?;
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| format!("failed to hash password with Argon2id: {e}"))?;
    Ok(hash.to_string())
}

/// Validate that a PHC string is a well-formed Argon2id hash (`$argon2id$...`).
pub fn validate_argon2id_hash(phc: &str) -> Result<(), String> {
    let trimmed = phc.trim();
    if !trimmed.starts_with("$argon2id$") {
        return Err("admin password hash must be an Argon2id PHC string ($argon2id$...)".to_string());
    }
    PasswordHash::new(trimmed)
        .map_err(|e| format!("invalid Argon2id PHC password hash: {e}"))?;
    Ok(())
}

/// Verify a plaintext password against an Argon2id PHC hash string.
pub fn verify_password_argon2id(password: &str, phc_hash: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(phc_hash) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

fn sha256_bytes(input: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(input);
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn random_url_token(num_bytes: usize) -> Result<String, String> {
    let mut buf = vec![0u8; num_bytes];
    getrandom::getrandom(&mut buf)
        .map_err(|e| format!("failed to generate random bytes: {e}"))?;
    Ok(URL_SAFE_NO_PAD.encode(&buf))
}

fn constant_time_str_eq(a: &str, b: &str) -> bool {
    let a_bytes = a.as_bytes();
    let b_bytes = b.as_bytes();
    if a_bytes.len() != b_bytes.len() {
        return false;
    }
    bool::from(a_bytes.ct_eq(b_bytes))
}

// ===========================================================================
// Server Auth Configuration (TOML + Env + Fail-Closed Validation)
// ===========================================================================

/// Optional TOML server configuration file (`server.toml`).
#[derive(Default, Deserialize)]
pub struct ServerFileConfig {
    #[serde(default)]
    pub auth: AuthFileSection,
    #[serde(default)]
    pub static_dir: Option<PathBuf>,
}

impl fmt::Debug for ServerFileConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerFileConfig")
            .field("auth", &self.auth)
            .field("static_dir", &self.static_dir)
            .finish()
    }
}

/// `[auth]` section of `server.toml`.
#[derive(Default, Deserialize)]
pub struct AuthFileSection {
    /// Argon2id PHC password hash (`$argon2id$...`).
    #[serde(default)]
    pub password_hash: Option<String>,
    /// Optional static Bearer token (e.g. for automation / MCP bootstrap).
    #[serde(default)]
    pub mcp_token: Option<String>,
    /// Force `Secure` cookie attribute (`Some(true)` / `Some(false)`), or `None` for HTTPS auto-detect.
    #[serde(default)]
    pub secure_cookies: Option<bool>,
    /// Allow unauthenticated access on loopback (`127.0.0.1` / `::1`) when no credentials are set.
    /// Defaults to `true`. Ignored on non-loopback addresses (always fail-closed).
    #[serde(default)]
    pub allow_anonymous_loopback: Option<bool>,
    /// Session TTL in seconds (default 7 days).
    #[serde(default)]
    pub session_ttl_secs: Option<u64>,
    /// Path to persist PAT hashes (`0600` JSON file).
    #[serde(default)]
    pub state_path: Option<PathBuf>,
    /// Trust `X-Forwarded-Proto` / `X-Forwarded-Host` / `X-Forwarded-For` from a reverse proxy.
    #[serde(default)]
    pub trusted_proxy_headers: Option<bool>,
}

impl fmt::Debug for AuthFileSection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthFileSection")
            .field(
                "password_hash",
                &self.password_hash.as_ref().map(|_| "<redacted>"),
            )
            .field("mcp_token", &self.mcp_token.as_ref().map(|_| "<redacted>"))
            .field("secure_cookies", &self.secure_cookies)
            .field("allow_anonymous_loopback", &self.allow_anonymous_loopback)
            .field("session_ttl_secs", &self.session_ttl_secs)
            .field("state_path", &self.state_path)
            .field("trusted_proxy_headers", &self.trusted_proxy_headers)
            .finish()
    }
}

/// Runtime authentication configuration for `teabloom-server`.
#[derive(Clone)]
pub struct AuthConfig {
    /// Argon2id PHC hash of the single admin password, if configured.
    pub admin_password_hash: Option<String>,
    /// SHA-256 digest of optional static `TEABLOOM_MCP_TOKEN`, if configured.
    pub static_bearer_sha256: Option<[u8; 32]>,
    /// Override for cookie `Secure` flag (`None` = auto-detect via `X-Forwarded-Proto: https`).
    pub secure_cookies: Option<bool>,
    /// Whether unauthenticated loopback access is permitted when no credentials are set.
    pub allow_anonymous_loopback: bool,
    /// Session cookie lifetime.
    pub session_ttl: Duration,
    /// Optional disk path for persisting PAT SHA-256 hashes (`0600` JSON).
    pub state_path: Option<PathBuf>,
    /// Whether to trust reverse-proxy headers (`X-Forwarded-Proto`, `X-Forwarded-Host`, `X-Forwarded-For`).
    pub trusted_proxy_headers: bool,
    /// Login rate-limit sliding window duration.
    pub login_rate_window: Duration,
    /// Maximum failed login attempts per IP within `login_rate_window`.
    pub login_max_failures: usize,
}

impl fmt::Debug for AuthConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthConfig")
            .field(
                "admin_password_hash",
                &self.admin_password_hash.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "static_bearer_sha256",
                &self.static_bearer_sha256.as_ref().map(|_| "<redacted>"),
            )
            .field("secure_cookies", &self.secure_cookies)
            .field("allow_anonymous_loopback", &self.allow_anonymous_loopback)
            .field("session_ttl", &self.session_ttl)
            .field("state_path", &self.state_path)
            .field("trusted_proxy_headers", &self.trusted_proxy_headers)
            .field("login_rate_window", &self.login_rate_window)
            .field("login_max_failures", &self.login_max_failures)
            .finish()
    }
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            admin_password_hash: None,
            static_bearer_sha256: None,
            secure_cookies: None,
            allow_anonymous_loopback: true,
            session_ttl: Duration::from_secs(DEFAULT_SESSION_TTL_SECS),
            state_path: None,
            trusted_proxy_headers: true,
            login_rate_window: Duration::from_secs(DEFAULT_LOGIN_RATE_WINDOW_SECS),
            login_max_failures: DEFAULT_LOGIN_MAX_FAILURES,
        }
    }
}

impl AuthConfig {
    /// Returns `true` if authentication is active (at least one credential is configured).
    pub fn is_enabled(&self) -> bool {
        self.admin_password_hash.is_some() || self.static_bearer_sha256.is_some()
    }

    /// Builder helper to set an Argon2id password hash.
    pub fn with_password_hash(mut self, phc_hash: impl Into<String>) -> Self {
        self.admin_password_hash = Some(phc_hash.into());
        self
    }

    /// Builder helper to hash a plaintext password with Argon2id immediately.
    pub fn with_plaintext_password(mut self, password: &str) -> Result<Self, String> {
        self.admin_password_hash = Some(hash_password_argon2id(password)?);
        Ok(self)
    }

    /// Builder helper to configure a static Bearer token (stored only as SHA-256).
    pub fn with_static_bearer_token(mut self, token: &str) -> Self {
        let trimmed = token.trim();
        if !trimmed.is_empty() {
            self.static_bearer_sha256 = Some(sha256_bytes(trimmed.as_bytes()));
        }
        self
    }

    pub fn with_secure_cookies(mut self, secure: Option<bool>) -> Self {
        self.secure_cookies = secure;
        self
    }

    pub fn with_state_path(mut self, path: Option<PathBuf>) -> Self {
        self.state_path = path;
        self
    }

    pub fn with_login_rate_limit(mut self, max_failures: usize, window: Duration) -> Self {
        self.login_max_failures = max_failures.max(1);
        self.login_rate_window = window;
        self
    }

    /// Default PAT state file path (`~/.config/teabloom/server-auth.json`).
    pub fn default_state_path() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("teabloom").join("server-auth.json"))
    }
}

/// Load an optional `server.toml` config file.
pub fn load_server_file_config(path: &Path) -> Result<ServerFileConfig, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read server auth config {}: {e}", path.display()))?;
    toml::from_str::<ServerFileConfig>(&raw)
        .map_err(|e| format!("failed to parse server auth config {}: {e}", path.display()))
}

/// Resolve [`AuthConfig`] (and optional `static_dir` from config file) from config file + env vars.
///
/// Environment variables take precedence over config file entries.
pub fn resolve_auth_config(
    config_file: Option<&Path>,
    env_password_hash: Option<&str>,
    env_password_plain: Option<&str>,
    env_mcp_token: Option<&str>,
    env_state_path: Option<&str>,
    env_secure_cookies: Option<&str>,
) -> Result<(AuthConfig, Option<PathBuf>), String> {
    let file_cfg = match config_file {
        Some(path) => load_server_file_config(path)?,
        None => ServerFileConfig::default(),
    };

    let mut cfg = AuthConfig::default();

    // Password hash precedence: TEABLOOM_ADMIN_PASSWORD_HASH > TEABLOOM_ADMIN_PASSWORD > file.auth.password_hash
    if let Some(hash) = env_password_hash
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        validate_argon2id_hash(hash)?;
        cfg.admin_password_hash = Some(hash.to_string());
    } else if let Some(plain) = env_password_plain.filter(|s| !s.is_empty()) {
        cfg.admin_password_hash = Some(hash_password_argon2id(plain)?);
    } else if let Some(hash) = file_cfg
        .auth
        .password_hash
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        validate_argon2id_hash(hash)?;
        cfg.admin_password_hash = Some(hash.to_string());
    }

    // Static MCP Bearer token precedence: TEABLOOM_MCP_TOKEN > file.auth.mcp_token
    if let Some(tok) = env_mcp_token.map(str::trim).filter(|s| !s.is_empty()) {
        cfg.static_bearer_sha256 = Some(sha256_bytes(tok.as_bytes()));
    } else if let Some(tok) = file_cfg
        .auth
        .mcp_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        cfg.static_bearer_sha256 = Some(sha256_bytes(tok.as_bytes()));
    }

    // Secure cookies flag
    cfg.secure_cookies = if let Some(raw) = env_secure_cookies
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match raw.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" => Some(true),
            "0" | "false" | "no" => Some(false),
            other => {
                return Err(format!(
                    "invalid {ENV_SECURE_COOKIES} value `{other}` (expected true or false)"
                ));
            }
        }
    } else {
        file_cfg.auth.secure_cookies
    };

    if let Some(allow) = file_cfg.auth.allow_anonymous_loopback {
        cfg.allow_anonymous_loopback = allow;
    }
    if let Some(ttl) = file_cfg.auth.session_ttl_secs {
        cfg.session_ttl = Duration::from_secs(ttl.max(60));
    }
    if let Some(trust) = file_cfg.auth.trusted_proxy_headers {
        cfg.trusted_proxy_headers = trust;
    }

    // PAT state persistence path
    if let Some(p) = env_state_path.map(str::trim).filter(|s| !s.is_empty()) {
        cfg.state_path = Some(PathBuf::from(p));
    } else if let Some(p) = file_cfg.auth.state_path {
        cfg.state_path = Some(p);
    } else if cfg.is_enabled() {
        cfg.state_path = AuthConfig::default_state_path();
    }

    Ok((cfg, file_cfg.static_dir))
}

/// Fail-closed startup security invariant check.
///
/// - Binding a non-loopback address (e.g. `0.0.0.0:8788` or a LAN IP) **requires** an admin
///   password hash (`TEABLOOM_ADMIN_PASSWORD_HASH`, `TEABLOOM_ADMIN_PASSWORD`, or config file).
///   Refuses startup otherwise.
/// - Binding loopback (`127.0.0.1` / `::1`) permits anonymous mode unless
///   `allow_anonymous_loopback = false`.
pub fn validate_startup_security(bind: SocketAddr, cfg: &AuthConfig) -> Result<(), String> {
    if let Some(hash) = cfg.admin_password_hash.as_deref() {
        validate_argon2id_hash(hash)?;
    }

    if !bind.ip().is_loopback() && cfg.admin_password_hash.is_none() {
        return Err(format!(
            "refusing to bind non-loopback address {bind} without configured admin credentials \
             (set {ENV_ADMIN_PASSWORD_HASH}, {ENV_ADMIN_PASSWORD}, or --auth-config)"
        ));
    }

    if bind.ip().is_loopback() && !cfg.allow_anonymous_loopback && !cfg.is_enabled() {
        return Err(format!(
            "refusing to start on {bind} with allow_anonymous_loopback=false and no credentials configured"
        ));
    }

    Ok(())
}

// ===========================================================================
// Runtime Auth State (Sessions, PATs, Login Rate Limiter)
// ===========================================================================

#[derive(Clone)]
struct SessionRecord {
    token_sha256: [u8; 32],
    csrf_token: String,
    expires_at: DateTime<Utc>,
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredPatRecord {
    id: String,
    name: String,
    prefix: String,
    sha256_hex: String,
    created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_used_at: Option<DateTime<Utc>>,
}

impl StoredPatRecord {
    fn digest_bytes(&self) -> Option<[u8; 32]> {
        let decoded = hex::decode(&self.sha256_hex).ok()?;
        if decoded.len() != 32 {
            return None;
        }
        let mut out = [0u8; 32];
        out.copy_from_slice(&decoded);
        Some(out)
    }

    fn to_public_info(&self) -> PatTokenInfo {
        PatTokenInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            prefix: self.prefix.clone(),
            created_at: self.created_at,
            expires_at: self.expires_at,
            last_used_at: self.last_used_at,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct PersistedAuthState {
    version: u32,
    tokens: Vec<StoredPatRecord>,
}

struct LoginRateLimiter {
    attempts: HashMap<String, VecDeque<Instant>>,
}

impl LoginRateLimiter {
    fn new() -> Self {
        Self {
            attempts: HashMap::new(),
        }
    }

    fn check_blocked(&mut self, key: &str, max_failures: usize, window: Duration) -> Option<u64> {
        let now = Instant::now();
        let queue = self.attempts.get_mut(key)?;
        while let Some(&front) = queue.front() {
            if now.duration_since(front) >= window {
                queue.pop_front();
            } else {
                break;
            }
        }
        if queue.len() >= max_failures {
            let oldest = *queue.front().unwrap();
            let remaining = window.saturating_sub(now.duration_since(oldest));
            Some(remaining.as_secs().max(1))
        } else {
            None
        }
    }

    fn record_failure(&mut self, key: &str, window: Duration) {
        let now = Instant::now();
        let queue = self.attempts.entry(key.to_string()).or_default();
        while let Some(&front) = queue.front() {
            if now.duration_since(front) >= window {
                queue.pop_front();
            } else {
                break;
            }
        }
        queue.push_back(now);
    }

    fn clear(&mut self, key: &str) {
        self.attempts.remove(key);
    }
}

/// Shared runtime authentication state held inside [`crate::AppState`].
pub struct AuthState {
    config: AuthConfig,
    sessions: RwLock<HashMap<[u8; 32], SessionRecord>>,
    pats: RwLock<Vec<StoredPatRecord>>,
    rate_limiter: RwLock<LoginRateLimiter>,
}

impl fmt::Debug for AuthState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let session_count = self.sessions.read().map(|s| s.len()).unwrap_or(0);
        let pat_count = self.pats.read().map(|p| p.len()).unwrap_or(0);
        f.debug_struct("AuthState")
            .field("config", &self.config)
            .field("active_sessions", &session_count)
            .field("active_pats", &pat_count)
            .finish()
    }
}

impl AuthState {
    /// Construct a new [`AuthState`], loading any persisted PAT hashes from `config.state_path`.
    pub fn new(config: AuthConfig) -> Result<Self, String> {
        let mut loaded_pats = Vec::new();
        if let Some(path) = config.state_path.as_deref()
            && path.exists()
        {
            let raw = fs::read_to_string(path).map_err(|e| {
                format!("failed to read auth state file {}: {e}", path.display())
            })?;
            let parsed: PersistedAuthState = serde_json::from_str(&raw).map_err(|e| {
                format!("failed to parse auth state file {}: {e}", path.display())
            })?;
            loaded_pats = parsed.tokens;
        }

        Ok(Self {
            config,
            sessions: RwLock::new(HashMap::new()),
            pats: RwLock::new(loaded_pats),
            rate_limiter: RwLock::new(LoginRateLimiter::new()),
        })
    }

    /// Construct an anonymous-loopback [`AuthState`] (no credentials configured).
    pub fn anonymous_loopback() -> Self {
        Self {
            config: AuthConfig::default(),
            sessions: RwLock::new(HashMap::new()),
            pats: RwLock::new(Vec::new()),
            rate_limiter: RwLock::new(LoginRateLimiter::new()),
        }
    }

    pub fn config(&self) -> &AuthConfig {
        &self.config
    }

    pub fn is_enabled(&self) -> bool {
        self.config.is_enabled()
    }

    fn persist_pats_locked(&self, pats: &[StoredPatRecord]) -> Result<(), String> {
        let Some(path) = self.config.state_path.as_deref() else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create auth state directory {}: {e}",
                    parent.display()
                )
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }

        let payload = PersistedAuthState {
            version: 1,
            tokens: pats.to_vec(),
        };
        let bytes = serde_json::to_vec_pretty(&payload)
            .map_err(|e| format!("failed to serialize auth state: {e}"))?;

        let seq = STATE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = path.with_extension(format!("json.tmp.{}.{seq}", std::process::id()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| format!("failed to create temp auth state file: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|e| format!("failed to write temp auth state file: {e}"))?;
        drop(file);

        fs::rename(&tmp_path, path).map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            format!("failed to replace auth state file: {e}")
        })?;
        Ok(())
    }

    fn create_session(&self) -> Result<(String, SessionRecord), String> {
        let raw_token = random_url_token(32)?;
        let csrf_token = random_url_token(24)?;
        let token_sha256 = sha256_bytes(raw_token.as_bytes());
        let ttl_secs = self.config.session_ttl.as_secs().min(i64::MAX as u64) as i64;
        let expires_at = Utc::now() + ChronoDuration::seconds(ttl_secs);

        let record = SessionRecord {
            token_sha256,
            csrf_token,
            expires_at,
        };

        if let Ok(mut guard) = self.sessions.write() {
            // Opportunistically prune expired sessions
            let now = Utc::now();
            guard.retain(|_, s| s.expires_at > now);
            guard.insert(token_sha256, record.clone());
        }

        Ok((raw_token, record))
    }

    fn verify_session(&self, raw_cookie: &str) -> Option<SessionRecord> {
        let digest = sha256_bytes(raw_cookie.as_bytes());
        let now = Utc::now();
        let guard = self.sessions.read().ok()?;
        let rec = guard.get(&digest)?;
        if !bool::from(rec.token_sha256.ct_eq(&digest)) {
            return None;
        }
        if rec.expires_at <= now {
            return None;
        }
        Some(rec.clone())
    }

    fn revoke_session(&self, digest: &[u8; 32]) {
        if let Ok(mut guard) = self.sessions.write() {
            guard.remove(digest);
        }
    }

    fn verify_bearer(&self, token: &str) -> Option<AuthIdentity> {
        if token.is_empty() {
            return None;
        }
        let digest = sha256_bytes(token.as_bytes());

        // 1. Check static TEABLOOM_MCP_TOKEN (constant-time)
        if let Some(expected) = self.config.static_bearer_sha256
            && bool::from(expected.ct_eq(&digest))
        {
            return Some(AuthIdentity::Bearer {
                token_id: None,
                token_name: Some("static-mcp-token".to_string()),
            });
        }

        // 2. Check stored PATs (constant-time scan over all active tokens)
        let now = Utc::now();
        let mut matched_idx: Option<usize> = None;
        if let Ok(guard) = self.pats.read() {
            for (idx, pat) in guard.iter().enumerate() {
                if let Some(stored) = pat.digest_bytes() {
                    let eq = bool::from(stored.ct_eq(&digest));
                    let not_expired = pat.expires_at.is_none_or(|exp| exp > now);
                    if eq && not_expired {
                        matched_idx = Some(idx);
                    }
                }
            }
        }

        if let Some(idx) = matched_idx
            && let Ok(mut guard) = self.pats.write()
            && let Some(pat) = guard.get_mut(idx)
        {
            pat.last_used_at = Some(now);
            let identity = AuthIdentity::Bearer {
                token_id: Some(pat.id.clone()),
                token_name: Some(pat.name.clone()),
            };
            let _ = self.persist_pats_locked(&guard);
            return Some(identity);
        }

        None
    }

    /// Create a new Personal Access Token, storing only its SHA-256 hash.
    pub fn create_pat(
        &self,
        name: &str,
        expires_in_days: Option<u32>,
    ) -> Result<(String, PatTokenInfo), String> {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed.len() > 128 {
            return Err("token name must be between 1 and 128 characters".to_string());
        }
        let random_part = random_url_token(32)?;
        let plaintext = format!("{PAT_PREFIX}{random_part}");
        let prefix_chars: String = random_part.chars().take(6).collect();
        let prefix = format!("{PAT_PREFIX}{prefix_chars}...");
        let id = format!("pat_{}", random_url_token(12)?);
        let sha256_hex = hex::encode(sha256_bytes(plaintext.as_bytes()));
        let now = Utc::now();
        let expires_at = expires_in_days.map(|days| now + ChronoDuration::days(i64::from(days)));

        let record = StoredPatRecord {
            id,
            name: trimmed.to_string(),
            prefix,
            sha256_hex,
            created_at: now,
            expires_at,
            last_used_at: None,
        };
        let info = record.to_public_info();

        let mut guard = self
            .pats
            .write()
            .map_err(|_| "auth state lock poisoned".to_string())?;
        guard.push(record);
        self.persist_pats_locked(&guard)?;

        Ok((plaintext, info))
    }

    pub fn list_pats(&self) -> Vec<PatTokenInfo> {
        self.pats
            .read()
            .map(|guard| guard.iter().map(StoredPatRecord::to_public_info).collect())
            .unwrap_or_default()
    }

    pub fn revoke_pat(&self, id: &str) -> Result<bool, String> {
        let mut guard = self
            .pats
            .write()
            .map_err(|_| "auth state lock poisoned".to_string())?;
        let before = guard.len();
        guard.retain(|p| p.id != id);
        let removed = guard.len() < before;
        if removed {
            self.persist_pats_locked(&guard)?;
        }
        Ok(removed)
    }
}

// ===========================================================================
// Request Identity & Middleware
// ===========================================================================

/// Authenticated caller identity attached to request extensions by [`auth_middleware`].
#[derive(Clone)]
pub enum AuthIdentity {
    Anonymous,
    Session {
        session_sha256: [u8; 32],
        csrf_token: String,
        expires_at: DateTime<Utc>,
    },
    Bearer {
        token_id: Option<String>,
        token_name: Option<String>,
    },
}

impl fmt::Debug for AuthIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Anonymous => write!(f, "AuthIdentity::Anonymous"),
            Self::Session { expires_at, .. } => f
                .debug_struct("AuthIdentity::Session")
                .field("expires_at", expires_at)
                .finish(),
            Self::Bearer {
                token_id,
                token_name,
            } => f
                .debug_struct("AuthIdentity::Bearer")
                .field("token_id", token_id)
                .field("token_name", token_name)
                .finish(),
        }
    }
}

fn unauthorized_json(message: &str) -> Response {
    let body = ApiError::new(ApiErrorCode::Unauthorized, message);
    let mut resp = (StatusCode::UNAUTHORIZED, Json(body)).into_response();
    resp.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Bearer realm=\"teabloom\""),
    );
    resp
}

fn forbidden_json(message: &str) -> Response {
    let body = ApiError::new(ApiErrorCode::Forbidden, message);
    (StatusCode::FORBIDDEN, Json(body)).into_response()
}

fn extract_cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    for value in headers.get_all(header::COOKIE) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for part in raw.split(';') {
            let trimmed = part.trim();
            if let Some((k, v)) = trimmed.split_once('=')
                && k.trim() == name
            {
                let val = v.trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

fn is_state_changing_method(method: &Method) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    )
}

fn is_https_request(headers: &HeaderMap, cfg: &AuthConfig) -> bool {
    if let Some(forced) = cfg.secure_cookies {
        return forced;
    }
    if !cfg.trusted_proxy_headers {
        return false;
    }
    if let Some(proto) = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        && proto
            .split(',')
            .next()
            .is_some_and(|p| p.trim().eq_ignore_ascii_case("https"))
    {
        return true;
    }
    if let Some(forwarded) = headers
        .get(header::FORWARDED)
        .and_then(|v| v.to_str().ok())
    {
        for item in forwarded.split(';') {
            if let Some((k, v)) = item.trim().split_once('=')
                && k.trim().eq_ignore_ascii_case("proto")
                && v.trim().trim_matches('"').eq_ignore_ascii_case("https")
            {
                return true;
            }
        }
    }
    false
}

fn build_session_cookie(value: &str, max_age_secs: u64, secure: bool) -> String {
    if secure {
        format!(
            "{SESSION_COOKIE_NAME}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age_secs}; Secure"
        )
    } else {
        format!(
            "{SESSION_COOKIE_NAME}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age_secs}"
        )
    }
}

fn extract_origin_host_port(origin: &str) -> Option<String> {
    let parsed = url::Url::parse(origin).ok()?;
    let host = parsed.host_str()?;
    match parsed.port() {
        Some(port) => Some(format!("{host}:{port}").to_ascii_lowercase()),
        None => Some(host.to_ascii_lowercase()),
    }
}

fn extract_request_host_port(headers: &HeaderMap, trusted_proxy: bool) -> Option<String> {
    let raw = if trusted_proxy {
        headers
            .get("x-forwarded-host")
            .or_else(|| headers.get(header::HOST))
    } else {
        headers.get(header::HOST)
    }
    .and_then(|v| v.to_str().ok())?;

    let first = raw.split(',').next()?.trim();
    if first.is_empty() {
        return None;
    }
    // Normalize default ports (:80 / :443) away so Origin https://example.com matches Host example.com:443
    let lower = first.to_ascii_lowercase();
    if let Some(stripped) = lower.strip_suffix(":80") {
        Some(stripped.to_string())
    } else if let Some(stripped) = lower.strip_suffix(":443") {
        Some(stripped.to_string())
    } else {
        Some(lower)
    }
}

/// Verify CSRF protection for cookie-authenticated state-changing requests.
fn verify_csrf(headers: &HeaderMap, session_csrf: &str, trusted_proxy: bool) -> Result<(), &'static str> {
    // 1. Block cross-site requests explicitly flagged by Fetch Metadata.
    if let Some(site) = headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        && site.trim().eq_ignore_ascii_case("cross-site")
    {
        return Err("cross-site state-changing request rejected");
    }

    // 2. If Origin header is present, it must match the request Host (never "null" or foreign host).
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        let origin_trimmed = origin.trim();
        if origin_trimmed.eq_ignore_ascii_case("null") {
            return Err("null Origin header rejected for state-changing request");
        }
        let origin_host = extract_origin_host_port(origin_trimmed)
            .ok_or("malformed Origin header on state-changing request")?;
        let req_host = extract_request_host_port(headers, trusted_proxy)
            .ok_or("missing Host header for Origin CSRF validation")?;
        if origin_host != req_host {
            return Err("Origin header does not match Host");
        }
    }

    // 3. If X-CSRF-Token is supplied, it must match the session's CSRF token in constant time.
    if let Some(provided) = headers
        .get(HeaderName::from_static(HEADER_CSRF_TOKEN))
        .and_then(|v| v.to_str().ok())
    {
        if constant_time_str_eq(provided.trim(), session_csrf) {
            return Ok(());
        }
        return Err("invalid X-CSRF-Token header");
    }

    // 4. Otherwise require a non-simple custom header (cannot be forged by cross-site HTML forms
    //    or simple CORS requests; sent automatically by RemoteHttpStore / XHR).
    let has_custom_header = headers
        .get(HeaderName::from_static(HEADER_REQUEST_ID))
        .or_else(|| headers.get("x-requested-with"))
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| !v.trim().is_empty());

    if has_custom_header {
        Ok(())
    } else {
        Err("missing X-CSRF-Token or custom request header for cookie-authenticated mutation")
    }
}

/// Unified Axum authentication middleware applied to `/api/v1/*`, `/api/v1/events`, and `/mcp`.
pub async fn auth_middleware(
    State(auth): State<Arc<AuthState>>,
    mut req: Request,
    next: Next,
) -> Response {
    if !auth.is_enabled() {
        req.extensions_mut().insert(AuthIdentity::Anonymous);
        return next.run(req).await;
    }

    // 1. Bearer token authentication (for MCP clients, CLI, RemoteHttpStore native)
    if let Some(raw_auth) = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(token) = raw_auth.strip_prefix("Bearer ") {
            if let Some(identity) = auth.verify_bearer(token.trim()) {
                req.extensions_mut().insert(identity);
                return next.run(req).await;
            }
            return unauthorized_json("Invalid or revoked Bearer token");
        }
        return unauthorized_json("Unsupported Authorization scheme; expected Bearer token");
    }

    // 2. Session Cookie authentication (for browser GPUI WASM client)
    if let Some(cookie_val) = extract_cookie_value(req.headers(), SESSION_COOKIE_NAME) {
        if let Some(session) = auth.verify_session(&cookie_val) {
            if is_state_changing_method(req.method())
                && let Err(reason) = verify_csrf(
                    req.headers(),
                    &session.csrf_token,
                    auth.config.trusted_proxy_headers,
                )
            {
                return forbidden_json(reason);
            }
            req.extensions_mut().insert(AuthIdentity::Session {
                session_sha256: session.token_sha256,
                csrf_token: session.csrf_token,
                expires_at: session.expires_at,
            });
            return next.run(req).await;
        }
        return unauthorized_json("Session expired or invalid");
    }

    unauthorized_json("Authentication required")
}

// ===========================================================================
// Auth HTTP Route Handlers
// ===========================================================================

#[derive(Deserialize)]
pub struct LoginRequest {
    pub password: String,
}

impl fmt::Debug for LoginRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginRequest")
            .field("password", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthMeResponse {
    pub authenticated: bool,
    pub auth_required: bool,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub csrf_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogoutResponse {
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatTokenInfo {
    pub id: String,
    pub name: String,
    pub prefix: String,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListTokensResponse {
    pub tokens: Vec<PatTokenInfo>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateTokenRequest {
    pub name: String,
    #[serde(default)]
    pub expires_in_days: Option<u32>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CreateTokenResponse {
    pub token: String,
    pub info: PatTokenInfo,
}

impl fmt::Debug for CreateTokenResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreateTokenResponse")
            .field("token", &"<redacted>")
            .field("info", &self.info)
            .finish()
    }
}

fn client_rate_limit_key(
    headers: &HeaderMap,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    trusted_proxy: bool,
) -> String {
    if trusted_proxy
        && let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok())
        && let Some(first) = xff.split(',').next().map(str::trim).filter(|s| !s.is_empty())
    {
        return first.to_string();
    }
    if let Some(ConnectInfo(addr)) = connect_info {
        return addr.ip().to_string();
    }
    "local".to_string()
}

/// `POST /api/v1/auth/login`
pub async fn login_handler(
    State(auth): State<Arc<AuthState>>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Json(req): Json<LoginRequest>,
) -> Response {
    let Some(expected_hash) = auth.config.admin_password_hash.clone() else {
        if !auth.is_enabled() {
            return (
                StatusCode::OK,
                Json(AuthMeResponse {
                    authenticated: true,
                    auth_required: false,
                    method: "anonymous".to_string(),
                    csrf_token: None,
                    expires_at: None,
                    token_name: None,
                }),
            )
                .into_response();
        }
        return unauthorized_json("Password login is not configured on this server");
    };

    let client_key = client_rate_limit_key(
        &headers,
        connect_info.map(|Extension(ci)| ci),
        auth.config.trusted_proxy_headers,
    );

    if let Ok(mut limiter) = auth.rate_limiter.write()
        && let Some(retry_after) = limiter.check_blocked(
            &client_key,
            auth.config.login_max_failures,
            auth.config.login_rate_window,
        )
    {
        let body = serde_json::json!({
            "code": "rate_limited",
            "message": "Too many failed login attempts; please try again later",
            "retry_after_seconds": retry_after,
        });
        let mut resp = (StatusCode::TOO_MANY_REQUESTS, Json(body)).into_response();
        if let Ok(val) = HeaderValue::from_str(&retry_after.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, val);
        }
        return resp;
    }

    let password = req.password;
    let verified = tokio::task::spawn_blocking(move || {
        verify_password_argon2id(&password, &expected_hash)
    })
    .await
    .unwrap_or(false);

    if !verified {
        if let Ok(mut limiter) = auth.rate_limiter.write() {
            limiter.record_failure(&client_key, auth.config.login_rate_window);
        }
        tracing::warn!(client = %client_key, "Failed admin login attempt");
        return unauthorized_json("Invalid credentials");
    }

    if let Ok(mut limiter) = auth.rate_limiter.write() {
        limiter.clear(&client_key);
    }

    let (raw_cookie, session) = match auth.create_session() {
        Ok(pair) => pair,
        Err(err) => {
            tracing::error!(error = %err, "Failed to create admin session");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError::new(
                    ApiErrorCode::Internal,
                    "Failed to create session",
                )),
            )
                .into_response();
        }
    };

    let secure = is_https_request(&headers, &auth.config);
    let cookie_header =
        build_session_cookie(&raw_cookie, auth.config.session_ttl.as_secs(), secure);

    let mut resp = (
        StatusCode::OK,
        Json(AuthMeResponse {
            authenticated: true,
            auth_required: true,
            method: "session".to_string(),
            csrf_token: Some(session.csrf_token),
            expires_at: Some(session.expires_at),
            token_name: None,
        }),
    )
        .into_response();

    if let Ok(val) = HeaderValue::from_str(&cookie_header) {
        resp.headers_mut().append(header::SET_COOKIE, val);
    }
    resp
}

/// `POST /api/v1/auth/logout`
pub async fn logout_handler(
    State(auth): State<Arc<AuthState>>,
    headers: HeaderMap,
    req: Request,
) -> Response {
    if let Some(AuthIdentity::Session { session_sha256, .. }) =
        req.extensions().get::<AuthIdentity>()
    {
        auth.revoke_session(session_sha256);
    }

    let secure = is_https_request(&headers, &auth.config);
    let clear_cookie = build_session_cookie("", 0, secure);
    let mut resp = (StatusCode::OK, Json(LogoutResponse { ok: true })).into_response();
    if let Ok(val) = HeaderValue::from_str(&clear_cookie) {
        resp.headers_mut().append(header::SET_COOKIE, val);
    }
    resp
}

/// `GET /api/v1/auth/me`
pub async fn me_handler(State(auth): State<Arc<AuthState>>, req: Request) -> Response {
    let identity = req
        .extensions()
        .get::<AuthIdentity>()
        .cloned()
        .unwrap_or(AuthIdentity::Anonymous);

    let body = match identity {
        AuthIdentity::Anonymous => AuthMeResponse {
            authenticated: true,
            auth_required: auth.is_enabled(),
            method: "anonymous".to_string(),
            csrf_token: None,
            expires_at: None,
            token_name: None,
        },
        AuthIdentity::Session {
            csrf_token,
            expires_at,
            ..
        } => AuthMeResponse {
            authenticated: true,
            auth_required: true,
            method: "session".to_string(),
            csrf_token: Some(csrf_token),
            expires_at: Some(expires_at),
            token_name: None,
        },
        AuthIdentity::Bearer { token_name, .. } => AuthMeResponse {
            authenticated: true,
            auth_required: true,
            method: "bearer".to_string(),
            csrf_token: None,
            expires_at: None,
            token_name,
        },
    };

    (StatusCode::OK, Json(body)).into_response()
}

/// `GET /api/v1/auth/tokens`
pub async fn list_tokens_handler(State(auth): State<Arc<AuthState>>) -> Json<ListTokensResponse> {
    Json(ListTokensResponse {
        tokens: auth.list_pats(),
    })
}

/// `POST /api/v1/auth/tokens`
pub async fn create_token_handler(
    State(auth): State<Arc<AuthState>>,
    Json(req): Json<CreateTokenRequest>,
) -> Response {
    match auth.create_pat(&req.name, req.expires_in_days) {
        Ok((token, info)) => (StatusCode::CREATED, Json(CreateTokenResponse { token, info })).into_response(),
        Err(msg) => (
            StatusCode::BAD_REQUEST,
            Json(ApiError::new(ApiErrorCode::InvalidValue, msg)),
        )
            .into_response(),
    }
}

/// `DELETE /api/v1/auth/tokens/{id}`
pub async fn delete_token_handler(
    State(auth): State<Arc<AuthState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    match auth.revoke_pat(&id) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(ApiError::new(
                ApiErrorCode::NotFound,
                format!("PAT `{id}` not found"),
            )),
        )
            .into_response(),
        Err(msg) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError::new(ApiErrorCode::Internal, msg)),
        )
            .into_response(),
    }
}

/// Return `true` when `AuthState` has no credentials configured and binds loopback.
pub fn is_loopback_anonymous(bind: SocketAddr, cfg: &AuthConfig) -> bool {
    bind.ip().is_loopback() && !cfg.is_enabled()
}

/// Re-export `Body` type for middleware tests if needed.
#[allow(dead_code)]
type _MiddlewareBody = Body;
