use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

/// Optional API-key auth: if `STRATOS_API_KEY` is set on the server, every /api request
/// except the index and the health check must include a matching `X-API-Key` header.
pub async fn auth(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if let Some(expected) = &state.cfg.api_key {
        let ok = req
            .headers()
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .map(|v| v == expected)
            .unwrap_or(false);
        if !ok {
            return (
                StatusCode::UNAUTHORIZED,
                [(header::CONTENT_TYPE, "application/json")],
                r#"{"error":"missing or invalid X-API-Key"}"#,
            )
                .into_response();
        }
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
            "environments": ["GET/PUT/DELETE /api/environments/{id}/vars"],
            "deployments": [
                "POST /api/deployments (deploy from source dir)",
                "GET /api/deployments?app=&env=&status=",
                "GET/DELETE /api/deployments/{id}",
                "POST /api/deployments/{id}/stop",
                "POST /api/deployments/{id}/start",
                "GET /api/deployments/{id}/logs?limit=&after_id=",
                "GET /api/deployments/{id}/logs/stream (SSE)",
                "GET /api/deployments/{id}/metrics?points="
            ],
            "platform": ["GET /api/health"]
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

/// Build the full application router.
pub fn routes(state: crate::state::AppState) -> axum::Router {
    use axum::routing::{delete, get, post};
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
        // env vars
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
        .layer(middleware::from_fn_with_state(state.clone(), auth));

    let api = public.merge(protected).with_state(state);
    axum::Router::new().route("/", get(index)).nest("/api", api)
}

