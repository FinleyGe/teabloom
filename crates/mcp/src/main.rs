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
    AuditContext, CoreService, FormulaEngine, PgStore, TeabloomConfig, current_app_version,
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
}

fn parse_cli_args<I: IntoIterator<Item = String>>(args: I) -> Result<CliArgs, String> {
    let mut transport = TransportMode::Stdio;
    let mut database_url = None;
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
                    .ok_or_else(|| "--database-url requires a PostgreSQL URL argument".to_string())?;
                database_url = Some(url);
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
    })
}

fn version_text() -> String {
    format!("teabloom-mcp {}", current_app_version())
}

fn help_text() -> String {
    format!(
        "teabloom-mcp {} — Teabloom Model Context Protocol Server\n\n\
         USAGE:\n  \
           teabloom-mcp [--http [ADDR]] [--database-url URL]\n\n\
         OPTIONS:\n  \
           --http [ADDR]         Serve Streamable HTTP instead of stdio (default: {DEFAULT_HTTP_ADDR})\n  \
           --database-url URL    Override DATABASE_URL / ~/.config/teabloom/config.toml\n  \
           -V, --version         Print version\n  \
           -h, --help            Print this help\n\n\
         ENVIRONMENT:\n  \
           DATABASE_URL          PostgreSQL connection string\n  \
           TEABLOOM_MCP_TOKEN    Bearer token required by --http mode\n",
        current_app_version()
    )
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

    let db_url = match args.database_url {
        Some(url) => url,
        None => match TeabloomConfig::load() {
            Ok((cfg, source)) => {
                tracing::info!("Loaded database config from {source:?}");
                cfg.database_url
            }
            Err(err) => {
                eprintln!("Error loading Teabloom config: {err}");
                std::process::exit(1);
            }
        },
    };

    let store = match PgStore::connect(&db_url).await {
        Ok(s) => s.with_audit_context(AuditContext::mcp()),
        Err(err) => {
            eprintln!("Error connecting to PostgreSQL: {err}");
            std::process::exit(1);
        }
    };
    if let Err(err) = store.run_migrations().await {
        eprintln!("Error running database migrations: {err}");
        std::process::exit(1);
    }

    let formula = FormulaEngine::new();
    let core = Arc::new(CoreService::from_store(store, formula));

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
    }
}
