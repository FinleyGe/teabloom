use std::net::SocketAddr;

use teabloom_core::current_app_version;

/// Default loopback bind address (avoids port 8080 and standalone `teabloom-mcp` 8787).
pub const DEFAULT_BIND_ADDR: &str = "127.0.0.1:8788";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliArgs {
    pub bind: SocketAddr,
    pub database_url: Option<String>,
    pub workspace: Option<String>,
}

pub fn version_text() -> String {
    format!("teabloom-server {}", current_app_version())
}

pub fn help_text() -> String {
    format!(
        "teabloom-server {} — Teabloom Unified REST API, SSE & MCP Server\n\n\
         USAGE:\n  \
           teabloom-server [--bind ADDR] [--workspace ID_OR_NAME] [--database-url URL]\n\n\
         OPTIONS:\n  \
           --bind ADDR               Address to listen on (default: {DEFAULT_BIND_ADDR})\n  \
           --workspace ID_OR_NAME    Select a named workspace profile from ~/.config/teabloom/config.toml\n  \
           --database-url URL        Override DATABASE_URL / --workspace / config.toml (postgres:// or sqlite://)\n  \
           -V, --version             Print version\n  \
           -h, --help                Print this help\n\n\
         ENVIRONMENT:\n  \
           TEABLOOM_SERVER_BIND      Default bind address if --bind is omitted\n  \
           DATABASE_URL              PostgreSQL (postgres://...) or local SQLite (sqlite://...) URL\n  \
           TEABLOOM_WORKSPACE        Default workspace id or name from config.toml\n",
        current_app_version()
    )
}

pub fn parse_cli_args<I: IntoIterator<Item = String>>(
    args: I,
    env_bind: Option<&str>,
) -> Result<CliArgs, String> {
    let default_bind_str = env_bind
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_BIND_ADDR);
    let mut bind: SocketAddr = default_bind_str
        .parse()
        .map_err(|e| format!("invalid TEABLOOM_SERVER_BIND address `{default_bind_str}`: {e}"))?;
    let mut database_url = None;
    let mut workspace = None;
    let mut iter = args.into_iter().skip(1);

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--bind" => {
                let addr_str = iter
                    .next()
                    .ok_or_else(|| "--bind requires a socket address (e.g. 127.0.0.1:8788)".to_string())?;
                bind = addr_str
                    .parse()
                    .map_err(|e| format!("invalid --bind address `{addr_str}`: {e}"))?;
            }
            "--database-url" => {
                let url = iter.next().ok_or_else(|| {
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
        bind,
        database_url,
        workspace,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_defaults_env_and_flags() {
        let def = parse_cli_args(["teabloom-server".to_string()], None).unwrap();
        assert_eq!(def.bind, DEFAULT_BIND_ADDR.parse().unwrap());
        assert_eq!(def.database_url, None);
        assert_eq!(def.workspace, None);

        let from_env =
            parse_cli_args(["teabloom-server".to_string()], Some("127.0.0.1:9876")).unwrap();
        assert_eq!(from_env.bind, "127.0.0.1:9876".parse().unwrap());

        let custom = parse_cli_args(
            [
                "teabloom-server".to_string(),
                "--bind".to_string(),
                "127.0.0.1:9999".to_string(),
                "--database-url".to_string(),
                "sqlite:///tmp/test.db".to_string(),
                "--workspace".to_string(),
                "local".to_string(),
            ],
            Some("127.0.0.1:9876"),
        )
        .unwrap();
        assert_eq!(custom.bind, "127.0.0.1:9999".parse().unwrap());
        assert_eq!(
            custom.database_url.as_deref(),
            Some("sqlite:///tmp/test.db")
        );
        assert_eq!(custom.workspace.as_deref(), Some("local"));

        let ver =
            parse_cli_args(["teabloom-server".to_string(), "--version".to_string()], None)
                .unwrap_err();
        assert_eq!(ver, version_text());

        let missing_bind =
            parse_cli_args(["teabloom-server".to_string(), "--bind".to_string()], None)
                .unwrap_err();
        assert!(missing_bind.contains("--bind"));
    }
}
