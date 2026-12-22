//! Pre-compressed static asset hosting for GPUI WASM (`--static-dir`).
//!
//! Features:
//! - Prefers pre-compressed `.br` (Brotli) then `.gz` (Gzip) variants when accepted by the client.
//! - Accurate MIME types (`application/wasm`, `application/javascript`, fonts, icons, HTML).
//! - Immutable 1-year `Cache-Control` for content-hashed assets (`.wasm`/`.js`/`.css`/`.ttf`/etc.)
//!   and `no-cache` for `index.html` and SPA fallback responses.
//! - Strict path-traversal & symlink-escape protection.
//! - Never intercepts `/api/*` or `/mcp` (returns JSON 404 for unknown API paths).

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{self, HeaderMap, HeaderValue};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use teabloom_core::{ApiError, ApiErrorCode};

/// Validated root directory for static WASM asset hosting.
#[derive(Debug, Clone)]
pub struct StaticFilesConfig {
    root: PathBuf,
}

impl StaticFilesConfig {
    /// Validate that `dir` exists and is a readable directory, canonicalizing its path.
    pub fn new(dir: impl AsRef<Path>) -> Result<Self, String> {
        let dir = dir.as_ref();
        if !dir.exists() {
            return Err(format!(
                "static directory `{}` does not exist",
                dir.display()
            ));
        }
        if !dir.is_dir() {
            return Err(format!(
                "static path `{}` is not a directory",
                dir.display()
            ));
        }
        let canonical = std::fs::canonicalize(dir).map_err(|e| {
            format!(
                "failed to canonicalize static directory `{}`: {e}",
                dir.display()
            )
        })?;
        Ok(Self { root: canonical })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NegotiatedEncoding {
    Brotli,
    Gzip,
    Identity,
}

impl NegotiatedEncoding {
    fn header_value(self) -> Option<HeaderValue> {
        match self {
            Self::Brotli => Some(HeaderValue::from_static("br")),
            Self::Gzip => Some(HeaderValue::from_static("gzip")),
            Self::Identity => None,
        }
    }
}

/// Check if an `Accept-Encoding` header accepts `target` (e.g. `"br"` or `"gzip"`),
/// respecting `q=0` exclusions.
fn accepts_encoding(headers: &HeaderMap, target: &str) -> bool {
    for val in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(raw) = val.to_str() else {
            continue;
        };
        for item in raw.split(',') {
            let mut parts = item.trim().split(';');
            let Some(name) = parts.next().map(str::trim) else {
                continue;
            };
            if !name.eq_ignore_ascii_case(target) {
                continue;
            }
            let mut rejected = false;
            for param in parts {
                if let Some((k, v)) = param.trim().split_once('=')
                    && k.trim().eq_ignore_ascii_case("q")
                    && let Ok(q) = v.trim().parse::<f32>()
                    && q <= 0.0
                {
                    rejected = true;
                }
            }
            if !rejected {
                return true;
            }
        }
    }
    false
}

/// Determine the MIME type from the logical (uncompressed) filename.
pub fn mime_type_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("wasm") => "application/wasm",
        Some("js") | Some("mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Detect whether a filename contains a content-hash segment (e.g. `app.a1b2c3d4.wasm`,
/// `teabloom-deadbeef01.js`, `inter-latin-1234abcd.ttf`) suitable for immutable 1-year caching.
pub fn is_content_hashed_asset(path: &Path) -> bool {
    let ext = match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
    {
        Some(e) => e,
        None => return false,
    };
    if !matches!(
        ext.as_str(),
        "wasm" | "js" | "mjs" | "css" | "ttf" | "woff2" | "woff" | "otf" | "svg" | "png" | "ico"
    ) {
        return false;
    }
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    // Check segments separated by '.', '-', or '_'; require at least 2 segments so a bare
    // filename like `deadbeef.js` is not misclassified, and require >= 8 hex chars.
    let segments: Vec<&str> = stem.split(['.', '-', '_']).collect();
    if segments.len() < 2 {
        return false;
    }
    segments.iter().skip(1).any(|seg| {
        seg.len() >= 8 && seg.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

/// Compute the `Cache-Control` header value for a logical asset path.
pub fn cache_control_for_path(logical_path: &Path, is_spa_fallback: bool) -> &'static str {
    if is_spa_fallback
        || logical_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("index.html"))
    {
        return "no-cache";
    }
    if is_content_hashed_asset(logical_path) {
        return "public, max-age=31536000, immutable";
    }
    "public, max-age=3600"
}

fn sanitize_relative_path(raw_path: &str) -> Option<PathBuf> {
    if raw_path.contains('\0') || raw_path.contains('\\') {
        return None;
    }
    let trimmed = raw_path.trim_start_matches('/');
    if trimmed.is_empty() {
        return Some(PathBuf::from("index.html"));
    }
    let mut rel = PathBuf::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(part) => rel.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if rel.as_os_str().is_empty() {
        Some(PathBuf::from("index.html"))
    } else {
        Some(rel)
    }
}

fn is_reserved_api_or_mcp_path(path: &str) -> bool {
    path == "/api"
        || path.starts_with("/api/")
        || path == "/mcp"
        || path.starts_with("/mcp/")
}

fn append_extension(path: &Path, extra_ext: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(extra_ext);
    PathBuf::from(os)
}

fn resolve_verified_file(root: &Path, candidate: &Path) -> Option<PathBuf> {
    let meta = std::fs::metadata(candidate).ok()?;
    if !meta.is_file() {
        return None;
    }
    let canonical = std::fs::canonicalize(candidate).ok()?;
    if canonical.starts_with(root) {
        Some(canonical)
    } else {
        None
    }
}

fn resolve_with_compression(
    root: &Path,
    rel: &Path,
    headers: &HeaderMap,
) -> Option<(PathBuf, NegotiatedEncoding)> {
    let base = root.join(rel);
    if accepts_encoding(headers, "br") {
        let br_path = append_extension(&base, ".br");
        if let Some(verified) = resolve_verified_file(root, &br_path) {
            return Some((verified, NegotiatedEncoding::Brotli));
        }
    }
    if accepts_encoding(headers, "gzip") {
        let gz_path = append_extension(&base, ".gz");
        if let Some(verified) = resolve_verified_file(root, &gz_path) {
            return Some((verified, NegotiatedEncoding::Gzip));
        }
    }
    resolve_verified_file(root, &base).map(|p| (p, NegotiatedEncoding::Identity))
}

/// Axum fallback handler serving pre-compressed static files with SPA fallback.
pub async fn serve_static_fallback(
    State(cfg): State<Arc<StaticFilesConfig>>,
    req: Request,
) -> Response {
    let uri_path = req.uri().path();

    // Never intercept /api/* or /mcp
    if is_reserved_api_or_mcp_path(uri_path) {
        return (
            StatusCode::NOT_FOUND,
            Json(ApiError::new(
                ApiErrorCode::NotFound,
                format!("Endpoint `{uri_path}` not found"),
            )),
        )
            .into_response();
    }

    let method = req.method().clone();
    if method != Method::GET && method != Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }

    let Some(rel_path) = sanitize_relative_path(uri_path) else {
        return StatusCode::BAD_REQUEST.into_response();
    };

    let headers = req.headers();
    let (disk_path, encoding, logical_path, is_spa_fallback) =
        if let Some((path, enc)) = resolve_with_compression(cfg.root(), &rel_path, headers) {
            (path, enc, rel_path, false)
        } else if rel_path.extension().is_none() {
            // SPA fallback to index.html for extension-less browser routes
            let index_rel = PathBuf::from("index.html");
            if let Some((path, enc)) = resolve_with_compression(cfg.root(), &index_rel, headers) {
                (path, enc, index_rel, true)
            } else {
                return StatusCode::NOT_FOUND.into_response();
            }
        } else {
            return StatusCode::NOT_FOUND.into_response();
        };

    let bytes = match tokio::fs::read(&disk_path).await {
        Ok(b) => b,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };

    let content_length = bytes.len();
    let content_type = mime_type_for_path(&logical_path);
    let cache_control = cache_control_for_path(&logical_path, is_spa_fallback);

    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(bytes)
    };

    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::OK;
    let resp_headers = resp.headers_mut();
    resp_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    resp_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    resp_headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    resp_headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if let Ok(len_val) = HeaderValue::from_str(&content_length.to_string()) {
        resp_headers.insert(header::CONTENT_LENGTH, len_val);
    }
    if let Some(enc_val) = encoding.header_value() {
        resp_headers.insert(header::CONTENT_ENCODING, enc_val);
    }

    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_hash_detection_matches_hashed_assets_only() {
        assert!(is_content_hashed_asset(Path::new("teabloom.a1b2c3d4.wasm")));
        assert!(is_content_hashed_asset(Path::new("assets/app-deadbeef0123.js")));
        assert!(is_content_hashed_asset(Path::new("fonts/inter-latin_01234567.ttf")));
        assert!(!is_content_hashed_asset(Path::new("index.html")));
        assert!(!is_content_hashed_asset(Path::new("teabloom.wasm")));
        assert!(!is_content_hashed_asset(Path::new("app.js")));
        assert!(!is_content_hashed_asset(Path::new("app.short.js")));
        assert!(!is_content_hashed_asset(Path::new("deadbeef.js")));
    }

    #[test]
    fn mime_types_and_cache_headers_match_requirements() {
        assert_eq!(mime_type_for_path(Path::new("app.wasm")), "application/wasm");
        assert_eq!(
            mime_type_for_path(Path::new("app.js")),
            "application/javascript; charset=utf-8"
        );
        assert_eq!(
            mime_type_for_path(Path::new("index.html")),
            "text/html; charset=utf-8"
        );
        assert_eq!(mime_type_for_path(Path::new("latin.ttf")), "font/ttf");
        assert_eq!(
            cache_control_for_path(Path::new("index.html"), false),
            "no-cache"
        );
        assert_eq!(
            cache_control_for_path(Path::new("teabloom.a1b2c3d4.wasm"), false),
            "public, max-age=31536000, immutable"
        );
    }

    #[test]
    fn sanitize_blocks_path_traversal() {
        assert!(sanitize_relative_path("/../etc/passwd").is_none());
        assert!(sanitize_relative_path("/assets/../../secret").is_none());
        assert!(sanitize_relative_path("/foo\\bar").is_none());
        assert_eq!(
            sanitize_relative_path("/"),
            Some(PathBuf::from("index.html"))
        );
        assert_eq!(
            sanitize_relative_path("/assets/app.js"),
            Some(PathBuf::from("assets/app.js"))
        );
    }
}
