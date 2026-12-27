use crate::error::ApiError;
use crate::state::AppState;
use crate::{events, gateway};
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

/// Does this request carry the API key (or is none needed)?
pub fn has_key(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(expected) = &state.cfg.api_key else { return true };
    let given = headers.get("x-api-key").map(|v| v.as_bytes()).unwrap_or_default();
    // Compare every byte regardless of where they differ, so timing reveals nothing about the key.
    given.len() == expected.len() && given.iter().zip(expected.as_bytes()).fold(0, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// Optional API-key auth: if `STRATOS_API_KEY` is set on the server, every /api request
/// except the index and the health check must include a matching `X-API-Key` header.
/// With `--demo`, reading is open to everyone, apart from environment variables.
pub async fn auth(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let open = state.cfg.demo && req.method() == Method::GET && !req.uri().path().contains("/vars");
    if !open && !has_key(&state, req.headers()) {
        return ApiError { status: StatusCode::UNAUTHORIZED, message: "missing or invalid X-API-Key".into() }.into_response();
    }
    next.run(req).await
}

/// Constant-response index documenting the API surface.
pub async fn index() -> Response {
    let body = serde_json::json!({
        "name": "stratos",
        "version": env!("CARGO_PKG_VERSION"),
        "endpoints": {
            "apps": ["GET/POST /api/apps", "GET/DELETE /api/apps/{id}", "POST/GET /api/apps/{id}/environments"],
            "environments": [
                "GET/PUT/DELETE /api/environments/{id}/vars",
                "POST /api/environments/{id}/rollback",
                "GET /api/environments/{id}/metrics?seconds="
            ],
            "deployments": [
                "POST /api/deployments (deploy from a git link)",
                "GET /api/deployments?app=&env=&status=",
                "GET/DELETE /api/deployments/{id}",
                "POST /api/deployments/{id}/stop",
                "POST /api/deployments/{id}/start",
                "GET /api/deployments/{id}/logs?limit=&after_id=",
                "GET /api/deployments/{id}/logs/stream (SSE)",
                "GET /api/deployments/{id}/metrics?points="
            ],
            "platform": ["GET /api/health", "GET /api/overview", "GET /api/events (SSE)"],
            "apps_served_at": ["http://{app}.{domain}/", "http://{app}--{env}.{domain}/", "/run/{app}/{env}/"]
        }
    });
    Response::builder()
        .status(200)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

pub mod apps;
pub mod deployments;
pub mod envs;
pub mod ui;

/// Build the full application router.
pub fn routes(state: crate::state::AppState) -> axum::Router {
    use axum::routing::{any, delete, get, post};
    use axum::middleware;

    // Open to everyone, so load balancers (e.g. Render's health check) and visitors can reach them.
    let public = axum::Router::new()
        .route("/", get(index))
        .route("/health", get(deployments::health));

    let protected = axum::Router::new()
        // apps
        .route("/apps", get(apps::list_apps).post(apps::create_app))
        .route("/apps/{id}", get(apps::get_app).delete(apps::delete_app))
        .route("/apps/{id}/environments", get(apps::list_envs).post(apps::create_env))
        // environments
        .route("/environments/{id}/rollback", post(deployments::rollback))
        .route("/environments/{id}/metrics", get(deployments::env_metrics))
        .route("/environments/{id}/vars", get(envs::list_vars).put(envs::put_var))
        .route("/environments/{id}/vars/{key}", delete(envs::delete_var))
        // deployments
        .route("/deployments", post(deployments::deploy).get(deployments::list_deployments))
        .route("/deployments/{id}", get(deployments::get_deployment).delete(deployments::delete_deployment))
        .route("/deployments/{id}/stop", post(deployments::stop_deployment))
        .route("/deployments/{id}/start", post(deployments::start_deployment))
        .route("/deployments/{id}/logs", get(deployments::get_logs))
        .route("/deployments/{id}/logs/stream", get(deployments::stream_logs))
        .route("/deployments/{id}/metrics", get(deployments::get_metrics))
        // dashboard
        .route("/overview", get(deployments::overview))
        .route("/events", get(events::stream))
        .layer(middleware::from_fn_with_state(state.clone(), auth));

    axum::Router::new()
        .route("/", get(ui::home))
        .route("/assets/{file}", get(ui::asset))
        .route("/run/{app}/{env}", any(gateway::add_slash))
        .route("/run/{app}/{env}/", any(gateway::by_path))
        .route("/run/{app}/{env}/{*rest}", any(gateway::by_path))
        .nest("/api", public.merge(protected))
        .fallback(|| async { ApiError::not_found("no such page") })
        .layer(middleware::from_fn_with_state(state.clone(), gateway::by_host))
        .with_state(state)
}
