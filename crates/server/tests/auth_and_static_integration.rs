use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use teabloom_core::protocol::{CreateTableRequest, HEADER_REQUEST_ID, ListTablesResponse};
use teabloom_core::{
    AuditContext, ColType, ColumnOptions, EVENTS_PATH, HEALTH_PATH, InMemoryStore, NewColumnDef,
    NewTableDef,
};
use teabloom_server::{
    AuthConfig, AuthMeResponse, AuthState, CreateTokenResponse, HEADER_CSRF_TOKEN,
    ListTokensResponse, LoginRequest, PAT_PREFIX, SESSION_COOKIE_NAME, StaticFilesConfig,
    build_app_state_from_store, build_mcp_config, build_router, hash_password_argon2id,
    resolve_auth_config, validate_startup_security, verify_password_argon2id,
};
use tower::ServiceExt;

fn test_bind_addr() -> SocketAddr {
    "127.0.0.1:8788".parse().unwrap()
}

fn temp_test_dir(prefix: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "teabloom_server_test_{prefix}_{}_{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn build_auth_app(
    auth_cfg: AuthConfig,
    static_files: Option<Arc<StaticFilesConfig>>,
) -> axum::Router {
    let store = Arc::new(
        InMemoryStore::with_sample_tables()
            .with_audit_context(AuditContext::desktop_with_actor(Some("Admin"))),
    );
    let auth = Arc::new(AuthState::new(auth_cfg).expect("init auth state"));
    let state = build_app_state_from_store(store)
        .expect("build in-memory app state")
        .with_sse_heartbeat_interval(Duration::from_millis(60))
        .with_auth(auth)
        .with_static_files(static_files);
    build_router(state, build_mcp_config(test_bind_addr()))
}

fn extract_session_cookie(headers: &axum::http::HeaderMap) -> Option<String> {
    for val in headers.get_all(header::SET_COOKIE) {
        let s = val.to_str().ok()?;
        if let Some(rest) = s.strip_prefix(&format!("{SESSION_COOKIE_NAME}=")) {
            let token = rest.split(';').next().unwrap_or("");
            return Some(token.to_string());
        }
    }
    None
}

fn sample_create_table_body(name: &str) -> Value {
    let req = CreateTableRequest {
        def: NewTableDef {
            name: name.to_string(),
            display_name: format!("Table {name}"),
            tree_enabled: true,
            primary_column_name: Some("title".to_string()),
            columns: vec![NewColumnDef {
                name: "title".to_string(),
                display_name: "Title".to_string(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 180.0,
            }],
        },
    };
    serde_json::to_value(req).unwrap()
}

// ===========================================================================
// 1. Fail-Closed Startup & Password Hash CLI
// ===========================================================================

#[test]
fn non_loopback_bind_without_credentials_is_rejected_fail_closed() {
    let non_loopback: SocketAddr = "0.0.0.0:8788".parse().unwrap();
    let lan_addr: SocketAddr = "192.168.1.42:8788".parse().unwrap();
    let loopback: SocketAddr = "127.0.0.1:8788".parse().unwrap();

    let empty = AuthConfig::default();
    assert!(validate_startup_security(loopback, &empty).is_ok());
    assert!(validate_startup_security(non_loopback, &empty).is_err());
    assert!(validate_startup_security(lan_addr, &empty).is_err());

    // Only MCP token without admin password hash is still rejected on non-loopback
    let only_token = AuthConfig::default().with_static_bearer_token("static-secret");
    assert!(validate_startup_security(non_loopback, &only_token).is_err());

    // Valid Argon2id password hash passes non-loopback validation
    let hash = hash_password_argon2id("correct-horse-battery-staple").unwrap();
    let secured = AuthConfig::default().with_password_hash(hash);
    assert!(validate_startup_security(non_loopback, &secured).is_ok());
    assert!(validate_startup_security(lan_addr, &secured).is_ok());
}

#[test]
fn binary_refuses_non_loopback_startup_without_credentials_and_hashes_passwords() {
    let bin = env!("CARGO_BIN_EXE_teabloom-server");

    // 1. Fail-closed process exit when binding 0.0.0.0 without password env/config
    let out = Command::new(bin)
        .args(["--bind", "0.0.0.0:0", "--database-url", "sqlite:///tmp/unused.db"])
        .env_remove("TEABLOOM_ADMIN_PASSWORD_HASH")
        .env_remove("TEABLOOM_ADMIN_PASSWORD")
        .env_remove("TEABLOOM_MCP_TOKEN")
        .env_remove("TEABLOOM_AUTH_CONFIG")
        .output()
        .expect("spawn teabloom-server");
    assert!(
        !out.status.success(),
        "expected non-zero exit for non-loopback without credentials"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("refusing to bind non-loopback address"),
        "unexpected stderr: {stderr}"
    );

    // 2. --hash-password reads stdin and prints a valid Argon2id PHC hash
    let mut child = Command::new(bin)
        .arg("--hash-password")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn --hash-password");
    {
        use std::io::Write as _;
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "s3cr3t-admin-pass").unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let hash = String::from_utf8(out.stdout).unwrap().trim().to_string();
    assert!(hash.starts_with("$argon2id$"), "hash={hash}");
    assert!(verify_password_argon2id("s3cr3t-admin-pass", &hash));
    assert!(!verify_password_argon2id("wrong-pass", &hash));
}

#[test]
fn config_file_and_env_resolution_and_debug_redaction() {
    let dir = temp_test_dir("cfg");
    let hash = hash_password_argon2id("my-top-secret").unwrap();
    let cfg_path = dir.join("server.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "[auth]\npassword_hash = \"{hash}\"\nmcp_token = \"super-secret-mcp-tok\"\nsecure_cookies = true\n"
        ),
    )
    .unwrap();

    let (resolved, _) =
        resolve_auth_config(Some(&cfg_path), None, None, None, None, None).unwrap();
    assert!(resolved.is_enabled());
    assert_eq!(resolved.secure_cookies, Some(true));

    // Debug output must NEVER leak password, hash, or token
    let dbg_cfg = format!("{resolved:?}");
    assert!(!dbg_cfg.contains("my-top-secret"));
    assert!(!dbg_cfg.contains(&hash));
    assert!(!dbg_cfg.contains("super-secret-mcp-tok"));

    let login_req = LoginRequest {
        password: "my-top-secret".to_string(),
    };
    assert!(!format!("{login_req:?}").contains("my-top-secret"));

    let _ = std::fs::remove_dir_all(&dir);
}

// ===========================================================================
// 2. Unified Auth Middleware: Zero Bypass Across REST, SSE, and MCP
// ===========================================================================

#[tokio::test]
async fn unauthenticated_requests_blocked_across_api_sse_and_mcp() {
    let cfg = AuthConfig::default()
        .with_plaintext_password("admin-pass-123")
        .unwrap();
    let app = build_auth_app(cfg, None);

    // /healthz remains public
    let resp = app
        .clone()
        .oneshot(Request::builder().uri(HEALTH_PATH).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Every protected entrypoint must return 401
    for (method, uri) in [
        (Method::GET, "/api/v1/tables"),
        (Method::POST, "/api/v1/tables"),
        (Method::GET, EVENTS_PATH),
        (Method::POST, "/mcp"),
        (Method::GET, "/mcp"),
        (Method::GET, "/api/v1/auth/me"),
        (Method::GET, "/api/v1/auth/tokens"),
        (Method::POST, "/api/v1/auth/logout"),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method.clone())
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "expected 401 for {method} {uri}"
        );
        assert!(
            resp.headers().contains_key(header::WWW_AUTHENTICATE),
            "expected WWW-Authenticate header for {method} {uri}"
        );
    }
}

// ===========================================================================
// 3. Login Cookie, HTTPS Secure Flag, Rate Limiting, CSRF & Logout Revocation
// ===========================================================================

#[tokio::test]
async fn login_cookie_csrf_rate_limit_and_logout_lifecycle() {
    let cfg = AuthConfig::default()
        .with_plaintext_password("correct-password")
        .unwrap()
        .with_login_rate_limit(3, Duration::from_secs(60));
    let app = build_auth_app(cfg, None);

    // 1. Trigger login rate limiter after 3 failed attempts from IP 203.0.113.10
    for _ in 0..3 {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/auth/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("x-forwarded-for", "203.0.113.10")
                    .body(Body::from(
                        serde_json::to_vec(&json!({ "password": "wrong" })).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
    let blocked = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-forwarded-for", "203.0.113.10")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "password": "correct-password" })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(blocked.headers().contains_key(header::RETRY_AFTER));

    // 2. Successful login from another IP over plain HTTP -> HttpOnly + SameSite=Lax (no Secure)
    let login_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-forwarded-for", "198.51.100.5")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "password": "correct-password" })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login_resp.status(), StatusCode::OK);
    let set_cookie = login_resp
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(set_cookie.contains("HttpOnly"), "cookie={set_cookie}");
    assert!(set_cookie.contains("SameSite=Lax"), "cookie={set_cookie}");
    assert!(!set_cookie.contains("Secure"), "plain HTTP cookie should not set Secure: {set_cookie}");
    let session_token = extract_session_cookie(login_resp.headers()).unwrap();
    assert!(!session_token.is_empty());

    let login_bytes = login_resp.into_body().collect().await.unwrap().to_bytes();
    let me: AuthMeResponse = serde_json::from_slice(&login_bytes).unwrap();
    assert!(me.authenticated);
    assert!(me.auth_required);
    assert_eq!(me.method, "session");
    let csrf_token = me.csrf_token.expect("session login must return csrf_token");

    // 3. Login over HTTPS proxy header -> includes Secure attribute
    let https_login = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-forwarded-for", "198.51.100.6")
                .header("x-forwarded-proto", "https")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "password": "correct-password" })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(https_login.status(), StatusCode::OK);
    let https_cookie = https_login
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(https_cookie.contains("Secure"), "HTTPS cookie must set Secure: {https_cookie}");

    // 4. Authenticated GET /api/v1/tables & /api/v1/auth/me & SSE /api/v1/events succeed
    let cookie_hdr = format!("{SESSION_COOKIE_NAME}={session_token}");
    let tables_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/tables")
                .header(header::COOKIE, &cookie_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tables_resp.status(), StatusCode::OK);
    let tables_bytes = tables_resp.into_body().collect().await.unwrap().to_bytes();
    let tables: ListTablesResponse = serde_json::from_slice(&tables_bytes).unwrap();
    assert!(tables.tables.iter().any(|t| t.name == "todos"));

    let sse_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(EVENTS_PATH)
                .header(header::COOKIE, &cookie_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let ct = sse_resp
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(ct.starts_with("text/event-stream"), "ct={ct}");

    // 5. CSRF protection on state-changing requests with Cookie
    // 5a. Missing X-CSRF-Token and custom header -> 403
    let no_csrf = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/tables")
                .header(header::COOKIE, &cookie_hdr)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&sample_create_table_body("csrf_fail_1")).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_csrf.status(), StatusCode::FORBIDDEN);

    // 5b. Wrong X-CSRF-Token -> 403
    let bad_csrf = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/tables")
                .header(header::COOKIE, &cookie_hdr)
                .header(HEADER_CSRF_TOKEN, "forged-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&sample_create_table_body("csrf_fail_2")).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_csrf.status(), StatusCode::FORBIDDEN);

    // 5c. Cross-site Origin mismatch -> 403 even with valid X-CSRF-Token
    let bad_origin = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/tables")
                .header(header::HOST, "localhost:8788")
                .header(header::ORIGIN, "https://evil.example")
                .header(header::COOKIE, &cookie_hdr)
                .header(HEADER_CSRF_TOKEN, &csrf_token)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&sample_create_table_body("csrf_fail_3")).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);

    // 5d. Sec-Fetch-Site: cross-site -> 403
    let cross_site = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/tables")
                .header("sec-fetch-site", "cross-site")
                .header(header::COOKIE, &cookie_hdr)
                .header(HEADER_CSRF_TOKEN, &csrf_token)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&sample_create_table_body("csrf_fail_4")).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cross_site.status(), StatusCode::FORBIDDEN);

    // 5e. Valid X-CSRF-Token + same-origin -> 201 Created
    let ok_csrf = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/tables")
                .header(header::HOST, "localhost:8788")
                .header(header::ORIGIN, "http://localhost:8788")
                .header(header::COOKIE, &cookie_hdr)
                .header(HEADER_CSRF_TOKEN, &csrf_token)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&sample_create_table_body("csrf_ok_1")).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_csrf.status(), StatusCode::CREATED);

    // 5f. RemoteHttpStore same-origin custom header (X-Teabloom-Request-Id) -> 201 Created
    let ok_custom = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/tables")
                .header(header::HOST, "localhost:8788")
                .header(header::ORIGIN, "http://localhost:8788")
                .header(header::COOKIE, &cookie_hdr)
                .header(HEADER_REQUEST_ID, "tb-42")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&sample_create_table_body("csrf_ok_2")).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_custom.status(), StatusCode::CREATED);

    // 6. Logout revokes session immediately server-side and clears cookie
    let logout_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/auth/logout")
                .header(header::COOKIE, &cookie_hdr)
                .header(HEADER_CSRF_TOKEN, &csrf_token)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(logout_resp.status(), StatusCode::OK);
    let clear_hdr = logout_resp
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(clear_hdr.contains("Max-Age=0"), "clear_hdr={clear_hdr}");

    // Reusing old cookie must immediately return 401
    let after_logout = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/tables")
                .header(header::COOKIE, &cookie_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(after_logout.status(), StatusCode::UNAUTHORIZED);
}

// ===========================================================================
// 4. Personal Access Tokens (PAT) & Bearer Auth Across API, SSE, and MCP
// ===========================================================================

#[tokio::test]
async fn pat_management_sha256_persistence_and_bearer_auth() {
    let dir = temp_test_dir("pat");
    let state_path = dir.join("server-auth.json");

    let cfg = AuthConfig::default()
        .with_plaintext_password("pat-admin-pw")
        .unwrap()
        .with_static_bearer_token("static-bootstrap-token-xyz")
        .with_state_path(Some(state_path.clone()));
    let app = build_auth_app(cfg.clone(), None);

    // Login first to manage PATs
    let login_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "password": "pat-admin-pw" })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let session_token = extract_session_cookie(login_resp.headers()).unwrap();
    let me: AuthMeResponse =
        serde_json::from_slice(&login_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    let csrf = me.csrf_token.unwrap();
    let cookie_hdr = format!("{SESSION_COOKIE_NAME}={session_token}");

    // Create a PAT
    let create_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/auth/tokens")
                .header(header::COOKIE, &cookie_hdr)
                .header(HEADER_CSRF_TOKEN, &csrf)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "name": "Claude Code MCP",
                        "expires_in_days": 30
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let created: CreateTokenResponse =
        serde_json::from_slice(&create_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert!(created.token.starts_with(PAT_PREFIX));
    assert_eq!(created.info.name, "Claude Code MCP");
    assert!(!format!("{created:?}").contains(&created.token));

    // Verify on-disk persistence: SHA-256 only, zero plaintext, 0600 permissions
    let disk_raw = std::fs::read_to_string(&state_path).unwrap();
    assert!(
        !disk_raw.contains(&created.token),
        "PAT plaintext must NEVER be written to disk"
    );
    assert!(disk_raw.contains("sha256_hex"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&state_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "auth state file must be 0600, got {mode:o}");
    }

    // List PATs: never returns plaintext
    let list_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/tokens")
                .header(header::COOKIE, &cookie_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_bytes = list_resp.into_body().collect().await.unwrap().to_bytes();
    assert!(!String::from_utf8_lossy(&list_bytes).contains(&created.token));
    let listed: ListTokensResponse = serde_json::from_slice(&list_bytes).unwrap();
    assert_eq!(listed.tokens.len(), 1);
    assert_eq!(listed.tokens[0].id, created.info.id);

    // Use PAT as Bearer token on /api/v1/tables (GET + POST without CSRF), /api/v1/events, /mcp
    let bearer_hdr = format!("Bearer {}", created.token);

    let api_get = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/tables")
                .header(header::AUTHORIZATION, &bearer_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(api_get.status(), StatusCode::OK);

    let api_post = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/tables")
                .header(header::AUTHORIZATION, &bearer_hdr)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&sample_create_table_body("pat_created_table")).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(api_post.status(), StatusCode::CREATED);

    let sse_pat = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(EVENTS_PATH)
                .header(header::AUTHORIZATION, &bearer_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_pat.status(), StatusCode::OK);

    let mcp_init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "pat-test", "version": "1.0" }
        }
    });
    let mcp_pat = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/mcp")
                .header(header::HOST, "127.0.0.1:8788")
                .header(header::AUTHORIZATION, &bearer_hdr)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "application/json, text/event-stream")
                .body(Body::from(serde_json::to_vec(&mcp_init).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mcp_pat.status(), StatusCode::OK);

    // Static TEABLOOM_MCP_TOKEN also works
    let static_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/me")
                .header(header::AUTHORIZATION, "Bearer static-bootstrap-token-xyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(static_ok.status(), StatusCode::OK);

    // Simulate restart: reload AuthState from disk -> PAT still authenticates
    let restarted_app = build_auth_app(cfg, None);
    let after_restart = restarted_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/tables")
                .header(header::AUTHORIZATION, &bearer_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(after_restart.status(), StatusCode::OK);

    // Revoke PAT -> immediately rejected with 401
    let revoke_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("/api/v1/auth/tokens/{}", created.info.id))
                .header(header::COOKIE, &cookie_hdr)
                .header(HEADER_CSRF_TOKEN, &csrf)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(revoke_resp.status(), StatusCode::NO_CONTENT);

    let revoked_use = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/tables")
                .header(header::AUTHORIZATION, &bearer_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(revoked_use.status(), StatusCode::UNAUTHORIZED);

    let _ = std::fs::remove_dir_all(&dir);
}

// ===========================================================================
// 5. Pre-Compressed Static Asset Hosting (.br / .gz / MIME / Cache / SPA)
// ===========================================================================

#[tokio::test]
async fn static_files_precompressed_br_gz_mime_cache_and_spa_fallback() {
    let dir = temp_test_dir("static");
    let assets_dir = dir.join("assets");
    let fonts_dir = dir.join("fonts");
    std::fs::create_dir_all(&assets_dir).unwrap();
    std::fs::create_dir_all(&fonts_dir).unwrap();

    // Write test assets + precompressed .br and .gz variants
    std::fs::write(dir.join("index.html"), b"<html><body>Teabloom SPA</body></html>").unwrap();
    std::fs::write(dir.join("index.html.br"), b"BROTLI_INDEX_BYTES").unwrap();
    std::fs::write(
        assets_dir.join("teabloom.a1b2c3d4.wasm"),
        b"\0asmRAW_WASM_BYTES",
    )
    .unwrap();
    std::fs::write(
        assets_dir.join("teabloom.a1b2c3d4.wasm.br"),
        b"BROTLI_WASM_BYTES",
    )
    .unwrap();
    std::fs::write(
        assets_dir.join("teabloom.a1b2c3d4.wasm.gz"),
        b"GZIP_WASM_BYTES",
    )
    .unwrap();
    std::fs::write(
        assets_dir.join("app-deadbeef01.js"),
        b"console.log('teabloom');",
    )
    .unwrap();
    std::fs::write(fonts_dir.join("inter-latin-1234abcd.ttf"), b"TTF_FONT_DATA").unwrap();

    let static_cfg = Arc::new(StaticFilesConfig::new(&dir).unwrap());
    let auth_cfg = AuthConfig::default()
        .with_plaintext_password("static-test-pw")
        .unwrap();
    let app = build_auth_app(auth_cfg, Some(static_cfg));

    // 1. Prefer .br over .gz when client accepts br
    let wasm_br = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/assets/teabloom.a1b2c3d4.wasm")
                .header(header::ACCEPT_ENCODING, "gzip, deflate, br")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wasm_br.status(), StatusCode::OK);
    assert_eq!(
        wasm_br.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/wasm"
    );
    assert_eq!(
        wasm_br.headers().get(header::CONTENT_ENCODING).unwrap(),
        "br"
    );
    assert_eq!(
        wasm_br.headers().get(header::CACHE_CONTROL).unwrap(),
        "public, max-age=31536000, immutable"
    );
    assert_eq!(
        wasm_br.headers().get(header::VARY).unwrap(),
        "Accept-Encoding"
    );
    assert_eq!(
        wasm_br.headers().get(header::CONTENT_LENGTH).unwrap(),
        &b"BROTLI_WASM_BYTES".len().to_string()
    );
    let body = wasm_br.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"BROTLI_WASM_BYTES");

    // 2. Fall back to .gz when client accepts gzip only
    let wasm_gz = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/assets/teabloom.a1b2c3d4.wasm")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wasm_gz.status(), StatusCode::OK);
    assert_eq!(
        wasm_gz.headers().get(header::CONTENT_ENCODING).unwrap(),
        "gzip"
    );
    assert_eq!(
        wasm_gz.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/wasm"
    );
    let body = wasm_gz.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"GZIP_WASM_BYTES");

    // 3. Serve uncompressed when client rejects br/gzip (q=0)
    let wasm_raw = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/assets/teabloom.a1b2c3d4.wasm")
                .header(header::ACCEPT_ENCODING, "br;q=0, gzip;q=0")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wasm_raw.status(), StatusCode::OK);
    assert!(wasm_raw.headers().get(header::CONTENT_ENCODING).is_none());
    let body = wasm_raw.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"\0asmRAW_WASM_BYTES");

    // 4. HEAD request returns Content-Length with empty body
    let wasm_head = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::HEAD)
                .uri("/assets/teabloom.a1b2c3d4.wasm")
                .header(header::ACCEPT_ENCODING, "br")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wasm_head.status(), StatusCode::OK);
    assert_eq!(
        wasm_head.headers().get(header::CONTENT_LENGTH).unwrap(),
        &b"BROTLI_WASM_BYTES".len().to_string()
    );
    let head_body = wasm_head.into_body().collect().await.unwrap().to_bytes();
    assert!(head_body.is_empty());

    // 5. Font & hashed JS MIME and immutable cache headers
    let font_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/fonts/inter-latin-1234abcd.ttf")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(font_resp.status(), StatusCode::OK);
    assert_eq!(
        font_resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "font/ttf"
    );
    assert_eq!(
        font_resp.headers().get(header::CACHE_CONTROL).unwrap(),
        "public, max-age=31536000, immutable"
    );

    // 6. index.html and SPA fallback routes get no-cache
    for path in ["/", "/index.html", "/tables/todos", "/settings/workspaces"] {
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "path={path}");
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache",
            "path={path}"
        );
    }

    // 7. Missing static asset with extension returns 404 (not index.html)
    let missing_wasm = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/assets/missing.wasm")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_wasm.status(), StatusCode::NOT_FOUND);

    // 8. SPA fallback NEVER intercepts /api/* or /mcp
    // Unauthenticated /api/v1/* (even unknown paths) is blocked by auth_middleware -> 401
    let unauth_unknown_api = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/does-not-exist")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_unknown_api.status(), StatusCode::UNAUTHORIZED);

    // Unknown /api/* outside v1 returns 404 JSON (never index.html)
    let unknown_api = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v2/does-not-exist")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unknown_api.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        unknown_api.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );

    let unauth_mcp = app
        .clone()
        .oneshot(Request::builder().uri("/mcp").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(unauth_mcp.status(), StatusCode::UNAUTHORIZED);

    // 9. Path traversal is blocked
    let traversal = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/../Cargo.toml")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        traversal.status() == StatusCode::BAD_REQUEST || traversal.status() == StatusCode::NOT_FOUND
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn reorder_views_enforces_auth_401_and_csrf_403() {
    let dir = std::env::temp_dir().join(format!(
        "teabloom-auth-reorder-views-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let auth_cfg = AuthConfig::default()
        .with_plaintext_password("reorder-auth-pass-1234")
        .expect("hash password");
    let store = Arc::new(
        InMemoryStore::new().with_audit_context(AuditContext::desktop_with_actor(Some("Admin"))),
    );
    let auth = Arc::new(AuthState::new(auth_cfg).expect("init auth state"));
    let state = build_app_state_from_store(store)
        .expect("build app state")
        .with_auth(auth);
    let core = state.core.clone();
    let app = build_router(state, build_mcp_config(test_bind_addr()));

    // Seed a table with two views directly in core.
    core.create_table(&teabloom_core::NewTableDef {
        name: "csrf_views_tbl".into(),
        display_name: "CSRF Views".into(),
        tree_enabled: true,
        primary_column_name: Some("title".into()),
        columns: vec![teabloom_core::NewColumnDef {
            name: "title".into(),
            display_name: "Title".into(),
            col_type: teabloom_core::ColType::Text,
            is_formula: false,
            formula_expr: None,
            options: Default::default(),
            width_px: 180.0,
        }],
    })
    .await
    .unwrap();
    let v1 = core.list_views("csrf_views_tbl").await.unwrap()[0].clone();
    let v2 = core
        .create_view(
            "csrf_views_tbl",
            "Second",
            teabloom_core::ViewType::Grid,
            &teabloom_core::ViewConfig::default(),
        )
        .await
        .unwrap();
    let body = serde_json::to_vec(&json!({ "view_ids": [v2.id, v1.id] })).unwrap();

    // 1. Unauthenticated -> 401 Unauthorized
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/v1/tables/csrf_views_tbl/views/reorder")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 2. Login to obtain session cookie + CSRF token
    let login_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "password": "reorder-auth-pass-1234" })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login_resp.status(), StatusCode::OK);
    let session_tok = extract_session_cookie(login_resp.headers()).expect("session cookie");
    let cookie_pair = format!("{SESSION_COOKIE_NAME}={session_tok}");
    let me_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/me")
                .header(header::COOKIE, &cookie_pair)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let me_bytes = axum::body::to_bytes(me_resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let me: AuthMeResponse = serde_json::from_slice(&me_bytes).unwrap();
    let csrf_token = me.csrf_token.expect("csrf_token");

    // 3. Missing CSRF token -> 403 Forbidden
    let no_csrf = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/v1/tables/csrf_views_tbl/views/reorder")
                .header(header::HOST, "localhost")
                .header(header::ORIGIN, "http://localhost")
                .header(header::COOKIE, &cookie_pair)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_csrf.status(), StatusCode::FORBIDDEN);

    // 4. Forged CSRF token -> 403 Forbidden
    let bad_csrf = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/v1/tables/csrf_views_tbl/views/reorder")
                .header(header::HOST, "localhost")
                .header(header::ORIGIN, "http://localhost")
                .header(header::COOKIE, &cookie_pair)
                .header(HEADER_CSRF_TOKEN, "wrong-csrf")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_csrf.status(), StatusCode::FORBIDDEN);

    // 5. Valid CSRF token + same-origin -> 200 OK with persisted order
    let ok_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/v1/tables/csrf_views_tbl/views/reorder")
                .header(header::HOST, "localhost")
                .header(header::ORIGIN, "http://localhost")
                .header(header::COOKIE, &cookie_pair)
                .header(HEADER_CSRF_TOKEN, &csrf_token)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let listed = core.list_views("csrf_views_tbl").await.unwrap();
    assert_eq!(
        listed.iter().map(|v| v.id).collect::<Vec<_>>(),
        vec![v2.id, v1.id]
    );

    // 6. POST /api/v1/tables/{table}/formulas/preview-default enforces 401 auth, 403 CSRF,
    //    200 valid preview with local_date, and 400 on invalid / timeout formulas.
    let preview_body = serde_json::json!({
        "col_name": "due_date",
        "col_type": "date",
        "formula_expr": "addDays(today(), 1)",
        "local_date": "2024-02-28"
    })
    .to_string();

    // 6a. Unauthenticated -> 401
    let unauth_preview = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/tables/csrf_views_tbl/formulas/preview-default")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(preview_body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_preview.status(), StatusCode::UNAUTHORIZED);

    // 6b. Cookie session without CSRF token -> 403
    let no_csrf_preview = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/tables/csrf_views_tbl/formulas/preview-default")
                .header(header::HOST, "localhost")
                .header(header::ORIGIN, "http://localhost")
                .header(header::COOKIE, &cookie_pair)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(preview_body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_csrf_preview.status(), StatusCode::FORBIDDEN);

    // 6c. Valid CSRF + local_date=2024-02-28 -> 200 OK with leap day 2024-02-29
    let ok_preview = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/tables/csrf_views_tbl/formulas/preview-default")
                .header(header::HOST, "localhost")
                .header(header::ORIGIN, "http://localhost")
                .header(header::COOKIE, &cookie_pair)
                .header(HEADER_CSRF_TOKEN, &csrf_token)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(preview_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_preview.status(), StatusCode::OK);
    let ok_bytes = axum::body::to_bytes(ok_preview.into_body(), 1024 * 64)
        .await
        .unwrap();
    let ok_json: serde_json::Value = serde_json::from_slice(&ok_bytes).unwrap();
    assert_eq!(
        ok_json["value"],
        serde_json::json!({ "kind": "date", "value": "2024-02-29" })
    );

    // 6d. Invalid formula (`today() + 7` on Date), malformed local_date, and infinite loop -> 400
    for bad_payload in [
        serde_json::json!({
            "col_name": "due_date",
            "col_type": "date",
            "formula_expr": "today() + 7",
            "local_date": "2026-12-28"
        }),
        serde_json::json!({
            "col_name": "due_date",
            "col_type": "date",
            "formula_expr": "today()",
            "local_date": "2026-02-30"
        }),
        serde_json::json!({
            "col_name": "due_date",
            "col_type": "date",
            "formula_expr": "while (true) {}",
            "local_date": "2026-12-28"
        }),
    ] {
        let bad_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/tables/csrf_views_tbl/formulas/preview-default")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, &cookie_pair)
                    .header(HEADER_CSRF_TOKEN, &csrf_token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(bad_payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);
    }

    // 6e. preview-trigger requires auth (401 without cookie) and succeeds with cookie + CSRF
    let unauth_trigger = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/tables/csrf_views_tbl/formulas/preview-trigger")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "col_name": "title",
                        "col_type": "text",
                        "formula_expr": "row.title ? row.title : 'empty'",
                        "sample_row": { "title": { "kind": "text", "value": "hi" } }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_trigger.status(), StatusCode::UNAUTHORIZED);

    let auth_trigger = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/tables/csrf_views_tbl/formulas/preview-trigger")
                .header(header::HOST, "localhost")
                .header(header::ORIGIN, "http://localhost")
                .header(header::COOKIE, &cookie_pair)
                .header(HEADER_CSRF_TOKEN, &csrf_token)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "col_name": "title",
                        "col_type": "text",
                        "formula_expr": "row.title ? concat('Done: ', row.title) : value",
                        "sample_row": { "title": { "kind": "text", "value": "Ship" } }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(auth_trigger.status(), StatusCode::OK);
    let trg_bytes = axum::body::to_bytes(auth_trigger.into_body(), 1024 * 64)
        .await
        .unwrap();
    let trg_json: serde_json::Value = serde_json::from_slice(&trg_bytes).unwrap();
    assert_eq!(
        trg_json["value"],
        serde_json::json!({ "kind": "text", "value": "Done: Ship" })
    );

    let _ = std::fs::remove_dir_all(&dir);
}
