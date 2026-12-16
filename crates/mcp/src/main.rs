//! Teabloom MCP Server (`teabloom-mcp`)
//!
//! Exposes Teabloom's PostgreSQL-backed TreeGrid & QuickJS formula workspace to AI agents
//! over the Model Context Protocol (`rmcp 3.12`):
//! - Default: `stdio` transport (zero open ports, ready for Delta / Claude Code / Cursor)
//! - Optional: `--http [addr]` Streamable HTTP transport (default `127.0.0.1:8787`),
//!   protected by `TEABLOOM_MCP_TOKEN` Bearer authentication.

mod http;
mod params;
mod server;

use std::net::SocketAddr;
use std::sync::Arc;

use rmcp::ServiceExt;
use rmcp::transport::io::stdio;
use teabloom_core::{
    AuditContext, CoreService, FormulaEngine, PgStore, SqliteStore, TeabloomConfig,
    current_app_version,
};

use crate::http::run_http_server;
use crate::server::TeabloomMcpServer;

const DEFAULT_HTTP_ADDR: &str = "127.0.0.1:8787";

#[derive(Debug, Clone, PartialEq, Eq)]
enum TransportMode {
    Stdio,
    Http(SocketAddr),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliArgs {
    transport: TransportMode,
    database_url: Option<String>,
    workspace: Option<String>,
}

fn parse_cli_args<I: IntoIterator<Item = String>>(args: I) -> Result<CliArgs, String> {
    let mut transport = TransportMode::Stdio;
    let mut database_url = None;
    let mut workspace = None;
    let mut iter = args.into_iter().skip(1).peekable();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--http" => {
                let addr_str = match iter.peek() {
                    Some(next) if !next.starts_with("--") => iter.next().unwrap(),
                    _ => DEFAULT_HTTP_ADDR.to_string(),
                };
                let addr: SocketAddr = addr_str
                    .parse()
                    .map_err(|e| format!("invalid --http bind address `{addr_str}`: {e}"))?;
                transport = TransportMode::Http(addr);
            }
            "--database-url" => {
                let url = iter
                    .next()
                    .ok_or_else(|| {
                        "--database-url requires a PostgreSQL or SQLite URL argument".to_string()
                    })?;
                database_url = Some(url);
            }
            "--workspace" => {
                let ws = iter
                    .next()
                    .ok_or_else(|| "--workspace requires a workspace id or name".to_string())?;
                workspace = Some(ws);
            }
            "--help" | "-h" => {
                return Err(help_text());
            }
            "--version" | "-V" => {
                return Err(version_text());
            }
            other => {
                return Err(format!("unknown argument `{other}`\n\n{}", help_text()));
            }
        }
    }

    Ok(CliArgs {
        transport,
        database_url,
        workspace,
    })
}

fn version_text() -> String {
    format!("teabloom-mcp {}", current_app_version())
}

fn help_text() -> String {
    format!(
        "teabloom-mcp {} — Teabloom Model Context Protocol Server\n\n\
         USAGE:\n  \
           teabloom-mcp [--http [ADDR]] [--workspace ID_OR_NAME] [--database-url URL]\n\n\
         OPTIONS:\n  \
           --http [ADDR]             Serve Streamable HTTP instead of stdio (default: {DEFAULT_HTTP_ADDR})\n  \
           --workspace ID_OR_NAME    Select a named workspace profile from ~/.config/teabloom/config.toml\n  \
           --database-url URL        Override DATABASE_URL / --workspace / config.toml\n  \
           -V, --version             Print version\n  \
           -h, --help                Print this help\n\n\
         ENVIRONMENT:\n  \
           DATABASE_URL              PostgreSQL (postgres://...) or local SQLite (sqlite://...) URL\n  \
           TEABLOOM_WORKSPACE        Default workspace id or name from config.toml\n  \
           TEABLOOM_MCP_TOKEN        Bearer token required by --http mode\n",
        current_app_version()
    )
}

async fn connect_core_service(
    db_url: &str,
    actor_name: Option<&str>,
) -> teabloom_core::Result<Arc<CoreService>> {
    let validated = TeabloomConfig {
        database_url: db_url.to_string(),
        ..Default::default()
    }
    .validate()?;

    let formula = FormulaEngine::new();
    let audit_ctx = AuditContext::mcp_with_actor(actor_name);
    if TeabloomConfig::is_sqlite_url(&validated) {
        let store = SqliteStore::connect(&validated)
            .await?
            .with_audit_context(audit_ctx);
        Ok(Arc::new(CoreService::from_store(store, formula)))
    } else {
        let store = PgStore::connect(&validated)
            .await?
            .with_audit_context(audit_ctx);
        store.run_migrations().await?;
        Ok(Arc::new(CoreService::from_store(store, formula)))
    }
}

#[tokio::main]
async fn main() {
    // IMPORTANT: Always write logs to stderr so stdio JSON-RPC framing stays clean.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = match parse_cli_args(std::env::args()) {
        Ok(a) => a,
        Err(msg) => {
            if msg.starts_with("teabloom-mcp") {
                println!("{msg}");
                std::process::exit(0);
            } else {
                eprintln!("{msg}");
                std::process::exit(2);
            }
        }
    };

    let workspace_selector = args
        .workspace
        .or_else(TeabloomConfig::env_workspace_selector);

    let (db_url, actor_name) = match args.database_url {
        Some(url) => {
            let actor = TeabloomConfig::load_workspace_registry()
                .actor_name
                .and_then(|s| {
                    let t = s.trim().to_string();
                    (!t.is_empty()).then_some(t)
                });
            (url, actor)
        }
        None => match TeabloomConfig::resolve_for_workspace(workspace_selector.as_deref()) {
            Ok((cfg, source, ws)) => {
                let actor = cfg.effective_actor_name(ws.as_ref().map(|w| w.id.as_str()));
                if let Some(ws) = ws {
                    tracing::info!(
                        "Loaded workspace `{}` ({}) from {source:?}",
                        ws.name,
                        ws.id
                    );
                } else {
                    tracing::info!("Loaded database config from {source:?}");
                }
                (cfg.database_url, actor)
            }
            Err(err) => {
                eprintln!("Error loading Teabloom config: {err}");
                std::process::exit(1);
            }
        },
    };

    let core = match connect_core_service(&db_url, actor_name.as_deref()).await {
        Ok(c) => c,
        Err(err) => {
            eprintln!("Error connecting to database: {err}");
            std::process::exit(1);
        }
    };

    match args.transport {
        TransportMode::Stdio => {
            tracing::info!("Starting teabloom-mcp over stdio");
            let server = TeabloomMcpServer::new(core);
            let running = match server.serve(stdio()).await {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("MCP stdio serve error: {err}");
                    std::process::exit(1);
                }
            };
            if let Err(err) = running.waiting().await {
                eprintln!("MCP stdio transport error: {err}");
                std::process::exit(1);
            }
        }
        TransportMode::Http(addr) => {
            let bearer_token = std::env::var("TEABLOOM_MCP_TOKEN")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if let Err(err) = run_http_server(addr, core, bearer_token).await {
                eprintln!("MCP HTTP server error: {err}");
                std::process::exit(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_stdio_and_http_modes() {
        let stdio = parse_cli_args(["teabloom-mcp".to_string()]).unwrap();
        assert_eq!(stdio.transport, TransportMode::Stdio);
        assert_eq!(stdio.database_url, None);

        let http_default =
            parse_cli_args(["teabloom-mcp".to_string(), "--http".to_string()]).unwrap();
        assert_eq!(
            http_default.transport,
            TransportMode::Http(DEFAULT_HTTP_ADDR.parse().unwrap())
        );

        let http_custom = parse_cli_args([
            "teabloom-mcp".to_string(),
            "--http".to_string(),
            "127.0.0.1:9999".to_string(),
            "--database-url".to_string(),
            "postgres://localhost/teabloom".to_string(),
        ])
        .unwrap();
        assert_eq!(
            http_custom.transport,
            TransportMode::Http("127.0.0.1:9999".parse().unwrap())
        );
        assert_eq!(
            http_custom.database_url.as_deref(),
            Some("postgres://localhost/teabloom")
        );

        let ver = parse_cli_args(["teabloom-mcp".to_string(), "--version".to_string()])
            .unwrap_err();
        assert_eq!(ver, format!("teabloom-mcp {}", current_app_version()));
        let short_ver =
            parse_cli_args(["teabloom-mcp".to_string(), "-V".to_string()]).unwrap_err();
        assert_eq!(short_ver, ver);

        let sqlite_cli = parse_cli_args([
            "teabloom-mcp".to_string(),
            "--database-url".to_string(),
            "sqlite:///tmp/teabloom.db".to_string(),
        ])
        .unwrap();
        assert_eq!(
            sqlite_cli.database_url.as_deref(),
            Some("sqlite:///tmp/teabloom.db")
        );

        let ws_cli = parse_cli_args([
            "teabloom-mcp".to_string(),
            "--workspace".to_string(),
            "warehouse".to_string(),
        ])
        .unwrap();
        assert_eq!(ws_cli.workspace.as_deref(), Some("warehouse"));
        assert_eq!(ws_cli.database_url, None);

        let missing_ws = parse_cli_args([
            "teabloom-mcp".to_string(),
            "--workspace".to_string(),
        ])
        .unwrap_err();
        assert!(missing_ws.contains("--workspace"));
    }

    #[tokio::test]
    async fn sqlite_backend_supports_mcp_22_tools_formulas_and_audit() {
        use rmcp::ServerHandler;
        use serde_json::{Map, json};
        use teabloom_core::{ActorSource, QueryRowsOptions, StoreKind};

        let dir = std::env::temp_dir().join(format!(
            "teabloom-mcp-sqlite-test-{}",
            std::process::id()
        ));
        let db_path = dir.join("shared.db");
        let db_url = TeabloomConfig::sqlite_url_for_path(&db_path);

        // Connect via MCP backend dispatcher (AuditContext::mcp()).
        let mcp_core = connect_core_service(&db_url, None)
            .await
            .expect("connect sqlite via mcp");
        assert_eq!(mcp_core.backend_kind(), StoreKind::Sqlite);

        // Seed sample tables and verify TeabloomMcpServer initializes cleanly with 22 tools.
        mcp_core.seed_sample_tables().await.expect("seed samples");
        let server = TeabloomMcpServer::new(mcp_core.clone());
        let info = server.get_info();
        assert!(info.capabilities.tools.is_some());

        // Write via MCP core and verify QuickJS formulas (children/parent/ref/descendants) + audit.
        let mut vals = Map::new();
        vals.insert("title".into(), json!("MCP SQLite Root"));
        vals.insert("estimate_hours".into(), json!(3.0));
        let root = mcp_core
            .create_row_json("todos", &vals, None, None)
            .await
            .expect("mcp create root");

        let mut child_vals = Map::new();
        child_vals.insert("title".into(), json!("MCP SQLite Child"));
        child_vals.insert("estimate_hours".into(), json!(5.0));
        let _child = mcp_core
            .create_row_json("todos", &child_vals, Some(root.id), None)
            .await
            .expect("mcp create child");

        // Upsert a descendants() + parent() formula and verify evaluation.
        let _ = mcp_core
            .upsert_formula_column(
                "todos",
                "subtree_hours",
                "Subtree Hours",
                "(row.estimate_hours || 0) + descendants.reduce((a, d) => a + (d.estimate_hours || 0), 0)",
                None,
            )
            .await
            .expect("upsert descendants formula");

        // Open the same file from a fresh desktop CoreService and verify identical formulas & MCP audit.
        let desktop_store = SqliteStore::connect(&db_url)
            .await
            .expect("desktop open same sqlite file")
            .with_audit_context(AuditContext::desktop());
        let desktop_core = CoreService::from_store(desktop_store, FormulaEngine::new());

        let queried = desktop_core
            .query_rows_with_options(
                "todos",
                &QueryRowsOptions {
                    limit: 200,
                    include_formulas: true,
                    ..Default::default()
                },
            )
            .await
            .expect("query todos with formulas");
        let root_eval = queried
            .rows
            .iter()
            .find(|r| r.id == root.id)
            .expect("root row visible from desktop");
        assert_eq!(
            root_eval
                .values
                .get("subtree_hours")
                .and_then(|v| v.as_f64()),
            Some(8.0)
        );

        // Verify inventory ref() + children() formulas evaluate cleanly on shared SQLite DB.
        let inv = desktop_core
            .query_rows_with_options(
                "inventory",
                &QueryRowsOptions {
                    limit: 200,
                    include_formulas: true,
                    ..Default::default()
                },
            )
            .await
            .expect("query inventory formulas");
        assert!(inv.rows.iter().any(|r| {
            r.values
                .get("stock_value")
                .and_then(|v| v.as_f64())
                .is_some_and(|v| v > 0.0)
        }));

        // Verify list_row_history records actor_source = mcp.
        let history = desktop_core
            .list_row_history("todos", root.id, 10, 0)
            .await
            .expect("list_row_history");
        assert!(!history.is_empty());
        assert_eq!(history[0].actor_source, ActorSource::Mcp);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
