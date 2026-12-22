//! Teabloom Unified Server (`teabloom-server`)
//!
//! Serves `/healthz`, `/api/v1/*` REST endpoints, `/api/v1/events` SSE realtime sync,
//! `/mcp` Streamable HTTP, lightweight single-admin authentication (Argon2id + Session Cookie + PAT),
//! and optional pre-compressed GPUI WASM static hosting on a single `axum 0.8` server sharing one
//! [`CoreService`].

pub mod auth;
pub mod broadcast;
pub mod cli;
pub mod error;
pub mod routes;
pub mod static_files;

use std::sync::Arc;

use rmcp::transport::streamable_http_server::StreamableHttpServerConfig;
use teabloom_core::{
    AuditContext, CoreService, FormulaEngine, PgStore, RealtimeEvent, SqliteStore, TeabloomConfig,
    WorkspaceStore,
};
use tokio::sync::broadcast as tokio_broadcast;

pub use auth::{
    AuthConfig, AuthIdentity, AuthMeResponse, AuthState, CreateTokenRequest, CreateTokenResponse,
    ENV_ADMIN_PASSWORD, ENV_ADMIN_PASSWORD_HASH, ENV_AUTH_CONFIG, ENV_AUTH_STATE_PATH,
    ENV_MCP_TOKEN, ENV_SECURE_COOKIES, HEADER_CSRF_TOKEN, ListTokensResponse, LoginRequest,
    LogoutResponse, PAT_PREFIX, PatTokenInfo, SESSION_COOKIE_NAME, hash_password_argon2id,
    is_loopback_anonymous, resolve_auth_config, validate_argon2id_hash, validate_startup_security,
    verify_password_argon2id,
};
pub use broadcast::BroadcastingStore;
pub use cli::{
    CliArgs, CliEnv, DEFAULT_BIND_ADDR, ENV_STATIC_DIR, help_text, parse_cli_args, version_text,
};
pub use error::{AppError, AppResult};
pub use routes::{
    AppState, DEFAULT_SSE_HEARTBEAT_INTERVAL, MAX_REQUEST_BODY_BYTES, build_router,
};
pub use static_files::{
    StaticFilesConfig, cache_control_for_path, is_content_hashed_asset, mime_type_for_path,
};

/// Default broadcast channel capacity for realtime SSE fan-out.
pub const EVENT_CHANNEL_CAPACITY: usize = 256;

/// Connect a PostgreSQL or SQLite store from a database URL and wrap it in [`AppState`] with
/// unified realtime fan-out (PG `LISTEN/NOTIFY` bridge or in-process `BroadcastingStore`).
pub async fn connect_app_state(
    db_url: &str,
    actor_name: Option<&str>,
) -> teabloom_core::Result<AppState> {
    let validated = TeabloomConfig {
        database_url: db_url.to_string(),
        ..Default::default()
    }
    .validate()?;

    let audit_ctx = AuditContext::desktop_with_actor(actor_name);
    let inner: Arc<dyn WorkspaceStore> = if TeabloomConfig::is_sqlite_url(&validated) {
        let store = SqliteStore::connect(&validated)
            .await?
            .with_audit_context(audit_ctx);
        Arc::new(store)
    } else {
        let store = PgStore::connect(&validated)
            .await?
            .with_audit_context(audit_ctx);
        store.run_migrations().await?;
        Arc::new(store)
    };

    build_app_state_from_store(inner)
}

/// Wrap any [`WorkspaceStore`] (including `InMemoryStore` or `SqliteStore` in tests) in
/// [`BroadcastingStore`] + [`CoreService`] and attach the PG `LISTEN/NOTIFY` fan-out task if the
/// store supports `subscribe_changes()`.
pub fn build_app_state_from_store(
    inner: Arc<dyn WorkspaceStore>,
) -> teabloom_core::Result<AppState> {
    let (events_tx, _) = tokio_broadcast::channel::<RealtimeEvent>(EVENT_CHANNEL_CAPACITY);
    let wrapped = BroadcastingStore::new(inner, events_tx.clone());
    let core = Arc::new(CoreService::from_store(wrapped, FormulaEngine::new()));

    // If the backing store provides a native change stream (PostgreSQL LISTEN/NOTIFY),
    // spawn a single shared bridge task that fans events out to all SSE subscribers.
    if let Some(mut rx) = core.subscribe_changes()? {
        let tx = events_tx.clone();
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                let _ = tx.send(ev);
            }
        });
    }

    Ok(AppState::new(core, events_tx))
}

/// Build an [`rmcp`] [`StreamableHttpServerConfig`] tailored for `bind_addr`.
pub fn build_mcp_config(bind_addr: std::net::SocketAddr) -> StreamableHttpServerConfig {
    let mut config = StreamableHttpServerConfig::default();
    if !bind_addr.ip().is_loopback() {
        config.allowed_hosts.push(bind_addr.ip().to_string());
        config.allowed_hosts.push(bind_addr.to_string());
    }
    config
}
