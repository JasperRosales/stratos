use crate::state::AppState;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
}

impl ApiError {
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self { status: StatusCode::BAD_REQUEST, message: msg.into() }
    }
    pub fn not_found(msg: impl Into<String>) -> Self {
        Self { status: StatusCode::NOT_FOUND, message: msg.into() }
    }
    pub fn unavailable(msg: impl Into<String>) -> Self {
        Self { status: StatusCode::SERVICE_UNAVAILABLE, message: msg.into() }
    }
    pub fn internal(msg: impl Into<String>) -> Self {
        Self { status: StatusCode::INTERNAL_SERVER_ERROR, message: msg.into() }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        if let sqlx::Error::RowNotFound = e {
            return ApiError::not_found("resource not found");
        }
        tracing::error!(error = %e, "database error");
        ApiError::internal("database error")
    }
}

impl From<std::io::Error> for ApiError {
    fn from(e: std::io::Error) -> Self {
        tracing::error!(error = %e, "io error");
        ApiError::internal("io error")
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

/// Shared helper: fetch a deployment row or 404.
pub async fn find_deployment(state: &AppState, id: &str) -> ApiResult<crate::models::Deployment> {
    sqlx::query_as::<_, crate::models::Deployment>(
        "SELECT * FROM deployments WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| ApiError::not_found(format!("deployment {id} not found")))
}

/// Shared helper: fetch an app row or 404.
pub async fn find_app(state: &AppState, id: &str) -> ApiResult<crate::models::App> {
    sqlx::query_as::<_, crate::models::App>("SELECT * FROM apps WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("app {id} not found")))
}

/// Shared helper: fetch an environment row or 404.
pub async fn find_env(state: &AppState, id: &str) -> ApiResult<crate::models::Environment> {
    sqlx::query_as::<_, crate::models::Environment>(
        "SELECT * FROM environments WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| ApiError::not_found(format!("environment {id} not found")))
}
