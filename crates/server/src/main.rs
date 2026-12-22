use std::net::SocketAddr;

use teabloom_core::{
    TeabloomConfig, display_database_target, sanitize_database_error,
};
use teabloom_server::{
    build_mcp_config, build_router, connect_app_state, parse_cli_args,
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

async fn run_server(bind: SocketAddr, db_url: &str, actor_name: Option<&str>) -> Result<(), String> {
    let state = connect_app_state(db_url, actor_name).await.map_err(|err| {
        let safe = sanitize_database_error(&err.to_string(), db_url);
        format!("Error connecting to database: {safe}")
    })?;

    let target = display_database_target(db_url);
    let store_kind = state.core.backend_kind();
    let mcp_config = build_mcp_config(bind);
    let mcp_cancel = mcp_config.cancellation_token.clone();
    let app = build_router(state, mcp_config);

    let listener = TcpListener::bind(bind)
        .await
        .map_err(|err| format!("Failed to bind {bind}: {err}"))?;
    let local_addr = listener.local_addr().unwrap_or(bind);

    tracing::info!(
        bind = %local_addr,
        store_kind = ?store_kind,
        target = %target,
        "teabloom-server listening (REST: /api/v1/*, SSE: /api/v1/events, MCP: /mcp)"
    );

    axum::serve(listener, app)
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
    let args = match parse_cli_args(std::env::args(), env_bind.as_deref()) {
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

    let (db_url, actor_name) = match resolve_database_config(args.database_url, args.workspace) {
        Ok(pair) => pair,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(1);
        }
    };

    if let Err(msg) = run_server(args.bind, &db_url, actor_name.as_deref()).await {
        eprintln!("{msg}");
        std::process::exit(1);
    }
}
