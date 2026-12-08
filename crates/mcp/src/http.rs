use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use http::{Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use teabloom_core::CoreService;
use tokio::net::TcpListener;

use crate::server::TeabloomMcpServer;

/// Constant-time comparison to avoid timing side channels on Bearer tokens.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(crate) fn verify_bearer_header(auth_header: Option<&str>, expected_token: &str) -> bool {
    let Some(raw) = auth_header else {
        return false;
    };
    let Some(token) = raw.strip_prefix("Bearer ") else {
        return false;
    };
    constant_time_eq(token.as_bytes(), expected_token.as_bytes())
}

fn unauthorized_response() -> Response<BoxBody<Bytes, Infallible>> {
    Response::builder()
        .status(StatusCode::UNAUTHORIZED)
        .header(header::WWW_AUTHENTICATE, "Bearer realm=\"teabloom-mcp\"")
        .header(header::CONTENT_TYPE, "application/json")
        .body(
            Full::new(Bytes::from_static(
                br#"{"error":"unauthorized","message":"Missing or invalid Bearer token"}"#,
            ))
            .boxed(),
        )
        .expect("valid unauthorized response")
}

pub(crate) async fn run_http_server(
    addr: SocketAddr,
    core: Arc<CoreService>,
    bearer_token: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    if !addr.ip().is_loopback() && bearer_token.is_none() {
        return Err(format!(
            "refusing to bind non-loopback address {addr} without TEABLOOM_MCP_TOKEN set"
        )
        .into());
    }
    if bearer_token.is_none() {
        tracing::warn!(
            "TEABLOOM_MCP_TOKEN is not set; HTTP MCP endpoint on {addr} is accepting unauthenticated loopback requests"
        );
    }

    let session_manager = Arc::new(LocalSessionManager::default());
    let mut config = StreamableHttpServerConfig::default();
    if !addr.ip().is_loopback() {
        config.allowed_hosts.push(addr.ip().to_string());
        config.allowed_hosts.push(addr.to_string());
    }
    let cancel_token = config.cancellation_token.clone();

    let mcp_service = Arc::new(StreamableHttpService::new(
        move || Ok(TeabloomMcpServer::new(core.clone())),
        session_manager,
        config,
    ));

    let listener = TcpListener::bind(addr).await?;
    tracing::info!(
        "teabloom-mcp Streamable HTTP listening on http://{addr}/mcp (auth: {})",
        if bearer_token.is_some() {
            "Bearer token"
        } else {
            "loopback-only (no token)"
        }
    );

    let bearer_token = Arc::new(bearer_token);
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);

    loop {
        tokio::select! {
            _ = &mut ctrl_c => {
                tracing::info!("Shutting down teabloom-mcp HTTP server...");
                cancel_token.cancel();
                break;
            }
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        tracing::warn!("TCP accept error: {err}");
                        continue;
                    }
                };
                let service = mcp_service.clone();
                let token = bearer_token.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let service = service.clone();
                        let token = token.clone();
                        async move {
                            if let Some(expected) = token.as_deref() {
                                let auth = req
                                    .headers()
                                    .get(header::AUTHORIZATION)
                                    .and_then(|v| v.to_str().ok());
                                if !verify_bearer_header(auth, expected) {
                                    return Ok::<_, Infallible>(unauthorized_response());
                                }
                            }
                            Ok::<_, Infallible>(service.handle(req).await)
                        }
                    });
                    if let Err(err) = http1::Builder::new().serve_connection(io, svc).await {
                        tracing::debug!("HTTP connection {peer} closed: {err}");
                    }
                });
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_auth_verifies_exact_token() {
        assert!(verify_bearer_header(Some("Bearer secret-123"), "secret-123"));
        assert!(!verify_bearer_header(Some("Bearer secret-124"), "secret-123"));
        assert!(!verify_bearer_header(Some("Basic secret-123"), "secret-123"));
        assert!(!verify_bearer_header(None, "secret-123"));
        assert!(!verify_bearer_header(Some("Bearer "), "secret-123"));
    }
}
