use std::io::BufRead as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use teabloom_core::{
    TeabloomConfig, display_database_target, sanitize_database_error,
};
use teabloom_server::{
    AuthState, CliEnv, ENV_ADMIN_PASSWORD, ENV_ADMIN_PASSWORD_HASH, ENV_AUTH_CONFIG,
    ENV_AUTH_STATE_PATH, ENV_MCP_TOKEN, ENV_SECURE_COOKIES, ENV_STATIC_DIR, StaticFilesConfig,
    build_mcp_config, build_router, connect_app_state, hash_password_argon2id, parse_cli_args,
    resolve_auth_config, validate_startup_security,
};
use tokio::net::TcpListener;

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

fn resolve_database_config(
    database_url: Option<String>,
    workspace: Option<String>,
) -> Result<(String, Option<String>), String> {
    let workspace_selector = workspace.or_else(TeabloomConfig::env_workspace_selector);
    match database_url {
        Some(url) => {
            let actor = TeabloomConfig::load_workspace_registry()
                .actor_name
                .and_then(|s| {
                    let t = s.trim().to_string();
                    (!t.is_empty()).then_some(t)
                });
            Ok((url, actor))
        }
        None => match TeabloomConfig::resolve_for_workspace(workspace_selector.as_deref()) {
            Ok((cfg, source, ws)) => {
                let actor = cfg.effective_actor_name(ws.as_ref().map(|w| w.id.as_str()));
                if let Some(ws) = ws {
                    tracing::info!(
                        workspace_name = %ws.name,
                        workspace_id = %ws.id,
                        source = ?source,
                        "Loaded workspace configuration"
                    );
                } else {
                    tracing::info!(source = ?source, "Loaded database configuration");
                }
                Ok((cfg.database_url, actor))
            }
            Err(err) => Err(format!("Error loading Teabloom config: {err}")),
        },
    }
}

fn run_hash_password_cli() -> Result<(), String> {
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| format!("failed to read password from stdin: {e}"))?;
    let password = line.trim_end_matches(['\r', '\n']);
    let hash = hash_password_argon2id(password)?;
    println!("{hash}");
    Ok(())
}

async fn run_server(
    bind: SocketAddr,
    db_url: &str,
    actor_name: Option<&str>,
    auth_state: Arc<AuthState>,
    static_files: Option<Arc<StaticFilesConfig>>,
) -> Result<(), String> {
    let state = connect_app_state(db_url, actor_name)
        .await
        .map_err(|err| {
            let safe = sanitize_database_error(&err.to_string(), db_url);
            format!("Error connecting to database: {safe}")
        })?
        .with_auth(auth_state.clone())
        .with_static_files(static_files.clone());

    let target = display_database_target(db_url);
    let store_kind = state.core.backend_kind();
    let mcp_config = build_mcp_config(bind);
    let mcp_cancel = mcp_config.cancellation_token.clone();
    let app = build_router(state, mcp_config);

    let listener = TcpListener::bind(bind)
        .await
        .map_err(|err| format!("Failed to bind {bind}: {err}"))?;
    let local_addr = listener.local_addr().unwrap_or(bind);

    if !auth_state.is_enabled() {
        tracing::warn!(
            bind = %local_addr,
            "Authentication is disabled in loopback-only mode (set TEABLOOM_ADMIN_PASSWORD_HASH to require login)"
        );
    }

    let auth_mode = if auth_state.is_enabled() {
        "enabled (cookie + bearer)"
    } else {
        "loopback-anonymous"
    };
    let static_dir_display = static_files
        .as_ref()
        .map(|s| s.root().display().to_string())
        .unwrap_or_else(|| "disabled".to_string());

    tracing::info!(
        bind = %local_addr,
        store_kind = ?store_kind,
        target = %target,
        auth = auth_mode,
        static_dir = %static_dir_display,
        "teabloom-server listening (REST: /api/v1/*, SSE: /api/v1/events, MCP: /mcp)"
    );

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal().await;
        tracing::info!("Shutdown signal received; draining teabloom-server...");
        mcp_cancel.cancel();
    })
    .await
    .map_err(|err| format!("Server error: {err}"))
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let env_bind = std::env::var("TEABLOOM_SERVER_BIND").ok();
    let env_static_dir = std::env::var(ENV_STATIC_DIR).ok();
    let env_auth_config = std::env::var(ENV_AUTH_CONFIG).ok();
    let cli_env = CliEnv {
        bind: env_bind.as_deref(),
        static_dir: env_static_dir.as_deref(),
        auth_config: env_auth_config.as_deref(),
    };

    let args = match parse_cli_args(std::env::args(), &cli_env) {
        Ok(a) => a,
        Err(msg) => {
            if msg.starts_with("teabloom-server") {
                println!("{msg}");
                std::process::exit(0);
            } else {
                eprintln!("{msg}");
                std::process::exit(2);
            }
        }
    };

    if args.hash_password {
        if let Err(msg) = run_hash_password_cli() {
            eprintln!("Error: {msg}");
            std::process::exit(1);
        }
        return;
    }

    let env_pw_hash = std::env::var(ENV_ADMIN_PASSWORD_HASH).ok();
    let env_pw_plain = std::env::var(ENV_ADMIN_PASSWORD).ok();
    let env_mcp_token = std::env::var(ENV_MCP_TOKEN).ok();
    let env_state_path = std::env::var(ENV_AUTH_STATE_PATH).ok();
    let env_secure_cookies = std::env::var(ENV_SECURE_COOKIES).ok();

    let (auth_config, file_static_dir) = match resolve_auth_config(
        args.auth_config.as_deref(),
        env_pw_hash.as_deref(),
        env_pw_plain.as_deref(),
        env_mcp_token.as_deref(),
        env_state_path.as_deref(),
        env_secure_cookies.as_deref(),
    ) {
        Ok(pair) => pair,
        Err(msg) => {
            eprintln!("Error loading auth configuration: {msg}");
            std::process::exit(1);
        }
    };

    // Fail-closed security validation BEFORE connecting to database or binding socket.
    if let Err(msg) = validate_startup_security(args.bind, &auth_config) {
        eprintln!("Security error: {msg}");
        std::process::exit(1);
    }

    let auth_state = match AuthState::new(auth_config) {
        Ok(s) => Arc::new(s),
        Err(msg) => {
            eprintln!("Error initializing auth state: {msg}");
            std::process::exit(1);
        }
    };

    let effective_static_dir: Option<PathBuf> = args.static_dir.or(file_static_dir);
    let static_files = match effective_static_dir {
        Some(dir) => match StaticFilesConfig::new(&dir) {
            Ok(cfg) => Some(Arc::new(cfg)),
            Err(msg) => {
                eprintln!("Error configuring static directory: {msg}");
                std::process::exit(1);
            }
        },
        None => None,
    };

    let (db_url, actor_name) = match resolve_database_config(args.database_url, args.workspace) {
        Ok(pair) => pair,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(1);
        }
    };

    if let Err(msg) = run_server(
        args.bind,
        &db_url,
        actor_name.as_deref(),
        auth_state,
        static_files,
    )
    .await
    {
        eprintln!("{msg}");
        std::process::exit(1);
    }
}
