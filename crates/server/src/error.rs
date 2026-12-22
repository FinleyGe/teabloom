use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use teabloom_core::{ApiError, CoreError};

/// Unified server error wrapper that maps [`CoreError`] losslessly into the shared
/// [`ApiError`] JSON envelope and semantic HTTP status code.
#[derive(Debug)]
pub struct AppError(pub CoreError);

impl From<CoreError> for AppError {
    fn from(err: CoreError) -> Self {
        Self(err)
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let wire = ApiError::from_core_error(&self.0);
        let status = StatusCode::from_u16(wire.http_status_code())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(wire)).into_response()
    }
}

pub type AppResult<T> = Result<T, AppError>;
