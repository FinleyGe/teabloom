use std::net::SocketAddr;
use std::path::PathBuf;

use teabloom_core::current_app_version;

use crate::auth::{
    ENV_ADMIN_PASSWORD, ENV_ADMIN_PASSWORD_HASH, ENV_AUTH_CONFIG, ENV_AUTH_STATE_PATH,
    ENV_MCP_TOKEN, ENV_SECURE_COOKIES,
};

/// Default loopback bind address (avoids port 8080 and standalone `teabloom-mcp` 8787).
pub const DEFAULT_BIND_ADDR: &str = "127.0.0.1:8788";

/// Environment variable for default static assets directory (`--static-dir`).
pub const ENV_STATIC_DIR: &str = "TEABLOOM_STATIC_DIR";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliArgs {
    pub bind: SocketAddr,
    pub database_url: Option<String>,
    pub workspace: Option<String>,
    pub static_dir: Option<PathBuf>,
    pub auth_config: Option<PathBuf>,
    pub hash_password: bool,
}

#[derive(Debug, Default, Clone)]
pub struct CliEnv<'a> {
    pub bind: Option<&'a str>,
    pub static_dir: Option<&'a str>,
    pub auth_config: Option<&'a str>,
}

pub fn version_text() -> String {
    format!("teabloom-server {}", current_app_version())
}

pub fn help_text() -> String {
    format!(
        "teabloom-server {} — Teabloom Unified REST API, SSE, MCP & Static Web Server\n\n\
         USAGE:\n  \
           teabloom-server [--bind ADDR] [--workspace ID_OR_NAME] [--database-url URL]\n                  \
                           [--static-dir DIR] [--auth-config FILE]\n  \
           teabloom-server --hash-password\n\n\
         OPTIONS:\n  \
           --bind ADDR               Address to listen on (default: {DEFAULT_BIND_ADDR})\n  \
           --workspace ID_OR_NAME    Select a named workspace profile from ~/.config/teabloom/config.toml\n  \
           --database-url URL        Override DATABASE_URL / --workspace / config.toml (postgres:// or sqlite://)\n  \
           --static-dir DIR          Serve GPUI WASM static assets from DIR (with .br/.gz & SPA fallback)\n  \
           --auth-config FILE        Optional TOML file for [auth] settings (password_hash, etc.)\n  \
           --hash-password           Read a password from stdin and print an Argon2id PHC hash\n  \
           -V, --version             Print version\n  \
           -h, --help                Print this help\n\n\
         ENVIRONMENT:\n  \
           TEABLOOM_SERVER_BIND      Default bind address if --bind is omitted\n  \
           DATABASE_URL              PostgreSQL (postgres://...) or local SQLite (sqlite://...) URL\n  \
           TEABLOOM_WORKSPACE        Default workspace id or name from config.toml\n  \
           {ENV_STATIC_DIR}       Default static assets directory if --static-dir is omitted\n  \
           {ENV_AUTH_CONFIG}      Default auth config TOML path if --auth-config is omitted\n  \
           {ENV_ADMIN_PASSWORD_HASH}  Argon2id PHC hash for admin login (required on non-loopback)\n  \
           {ENV_ADMIN_PASSWORD}       Plaintext admin password (hashed with Argon2id on startup)\n  \
           {ENV_MCP_TOKEN}        Optional static Bearer token for /mcp and /api/v1/*\n  \
           {ENV_AUTH_STATE_PATH}  Path to persist PAT SHA-256 hashes (0600 JSON)\n  \
           {ENV_SECURE_COOKIES}   Force Secure cookie flag (true/false; default auto via HTTPS headers)\n",
        current_app_version()
    )
}

pub fn parse_cli_args<I: IntoIterator<Item = String>>(
    args: I,
    env: &CliEnv<'_>,
) -> Result<CliArgs, String> {
    let default_bind_str = env
        .bind
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_BIND_ADDR);
    let mut bind: SocketAddr = default_bind_str
        .parse()
        .map_err(|e| format!("invalid TEABLOOM_SERVER_BIND address `{default_bind_str}`: {e}"))?;
    let mut database_url = None;
    let mut workspace = None;
    let mut static_dir = env
        .static_dir
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut auth_config = env
        .auth_config
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut hash_password = false;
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
            "--static-dir" => {
                let dir = iter
                    .next()
                    .ok_or_else(|| "--static-dir requires a directory path".to_string())?;
                static_dir = Some(PathBuf::from(dir));
            }
            "--auth-config" => {
                let path = iter
                    .next()
                    .ok_or_else(|| "--auth-config requires a file path".to_string())?;
                auth_config = Some(PathBuf::from(path));
            }
            "--hash-password" => {
                hash_password = true;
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
        static_dir,
        auth_config,
        hash_password,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_defaults_env_and_flags() {
        let def = parse_cli_args(["teabloom-server".to_string()], &CliEnv::default()).unwrap();
        assert_eq!(def.bind, DEFAULT_BIND_ADDR.parse().unwrap());
        assert_eq!(def.database_url, None);
        assert_eq!(def.workspace, None);
        assert_eq!(def.static_dir, None);
        assert_eq!(def.auth_config, None);
        assert!(!def.hash_password);

        let from_env = parse_cli_args(
            ["teabloom-server".to_string()],
            &CliEnv {
                bind: Some("127.0.0.1:9876"),
                static_dir: Some("/srv/teabloom-web"),
                auth_config: Some("/etc/teabloom/server.toml"),
            },
        )
        .unwrap();
        assert_eq!(from_env.bind, "127.0.0.1:9876".parse().unwrap());
        assert_eq!(from_env.static_dir, Some(PathBuf::from("/srv/teabloom-web")));
        assert_eq!(
            from_env.auth_config,
            Some(PathBuf::from("/etc/teabloom/server.toml"))
        );

        let custom = parse_cli_args(
            [
                "teabloom-server".to_string(),
                "--bind".to_string(),
                "127.0.0.1:9999".to_string(),
                "--database-url".to_string(),
                "sqlite:///tmp/test.db".to_string(),
                "--workspace".to_string(),
                "local".to_string(),
                "--static-dir".to_string(),
                "./dist/web".to_string(),
                "--auth-config".to_string(),
                "./server.toml".to_string(),
            ],
            &CliEnv {
                bind: Some("127.0.0.1:9876"),
                static_dir: None,
                auth_config: None,
            },
        )
        .unwrap();
        assert_eq!(custom.bind, "127.0.0.1:9999".parse().unwrap());
        assert_eq!(
            custom.database_url.as_deref(),
            Some("sqlite:///tmp/test.db")
        );
        assert_eq!(custom.workspace.as_deref(), Some("local"));
        assert_eq!(custom.static_dir, Some(PathBuf::from("./dist/web")));
        assert_eq!(custom.auth_config, Some(PathBuf::from("./server.toml")));

        let hp = parse_cli_args(
            ["teabloom-server".to_string(), "--hash-password".to_string()],
            &CliEnv::default(),
        )
        .unwrap();
        assert!(hp.hash_password);

        let ver = parse_cli_args(
            ["teabloom-server".to_string(), "--version".to_string()],
            &CliEnv::default(),
        )
        .unwrap_err();
        assert_eq!(ver, version_text());

        let missing_bind = parse_cli_args(
            ["teabloom-server".to_string(), "--bind".to_string()],
            &CliEnv::default(),
        )
        .unwrap_err();
        assert!(missing_bind.contains("--bind"));
    }
}
