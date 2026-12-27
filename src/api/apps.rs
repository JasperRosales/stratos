use crate::error::{find_app, ApiError, ApiResult};
use crate::deploy::{release, runner};
use crate::models::{valid_name, App, AppDetail, CreateApp, CreateEnv, EnvSummary, Environment, LIVE};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use uuid::Uuid;

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

pub async fn create_app(State(state): State<AppState>, Json(req): Json<CreateApp>) -> ApiResult<(StatusCode, Json<App>)> {
    let name = req.name.trim();
    if !valid_name(name, 64) {
        return Err(ApiError::bad_request("app name must be 1-64 chars: alphanumeric, '-' or '_'"));
    }

    let exists = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM apps WHERE name = ?")
        .bind(name)
        .fetch_one(&state.db)
        .await?;
    if exists > 0 {
        return Err(ApiError::bad_request(format!("app '{name}' already exists")));
    }

    let app = App {
        id: Uuid::new_v4().to_string(),
        name: name.to_string(),
        description: req.description,
        created_at: now(),
    };
    sqlx::query("INSERT INTO apps (id, name, description, created_at) VALUES (?, ?, ?, ?)")
        .bind(&app.id)
        .bind(&app.name)
        .bind(&app.description)
        .bind(&app.created_at)
        .execute(&state.db)
        .await?;
    Ok((StatusCode::CREATED, Json(app)))
}

pub async fn list_apps(State(state): State<AppState>) -> ApiResult<Json<Vec<App>>> {
    let apps = sqlx::query_as::<_, App>("SELECT * FROM apps ORDER BY created_at").fetch_all(&state.db).await?;
    Ok(Json(apps))
}

pub async fn get_app(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<AppDetail>> {
    let app = find_app(&state, &id).await?;
    let environments = sqlx::query_as::<_, EnvSummary>(&format!(
        "SELECT e.*, (SELECT COUNT(*) FROM deployments d WHERE d.env_id = e.id AND d.status IN {LIVE}) \
         AS active_deployments FROM environments e WHERE app_id = ? ORDER BY name"
    ))
    .bind(&app.id)
    .fetch_all(&state.db)
    .await?;
    Ok(Json(AppDetail { app, environments }))
}

pub async fn delete_app(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    let app = find_app(&state, &id).await?;

    // Keep new deployments out while we stop the live ones and delete the rest.
    let _admission = state.admission.lock().await;
    let deployments: Vec<(String, String)> = sqlx::query_as("SELECT id, driver FROM deployments WHERE app_id = ?")
        .bind(&app.id)
        .fetch_all(&state.db)
        .await?;
    futures::future::join_all(deployments.iter().map(|(id, _)| runner::stop(&state, id))).await;
    let envs: Vec<String> =
        sqlx::query_scalar("SELECT id FROM environments WHERE app_id = ?").bind(&app.id).fetch_all(&state.db).await?;
    sqlx::query("DELETE FROM apps WHERE id = ?").bind(&app.id).execute(&state.db).await?;
    for (id, driver) in &deployments {
        release::discard(&state, id, driver).await;
    }
    for env_id in &envs {
        let _ = tokio::fs::remove_dir_all(release::cargo_cache(&state, env_id)).await;
    }
    Ok(StatusCode::NO_CONTENT)
}

pub async fn create_env(
    State(state): State<AppState>,
    Path(app_id): Path<String>,
    Json(req): Json<CreateEnv>,
) -> ApiResult<(StatusCode, Json<Environment>)> {
    let app = find_app(&state, &app_id).await?;
    let name = req.name.trim();
    if !valid_name(name, 32) {
        return Err(ApiError::bad_request("env name must be 1-32 chars: alphanumeric, '-' or '_'"));
    }

    let exists = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM environments WHERE app_id = ? AND name = ?")
        .bind(&app.id)
        .bind(name)
        .fetch_one(&state.db)
        .await?;
    if exists > 0 {
        return Err(ApiError::bad_request(format!("environment '{name}' already exists for app '{}'", app.name)));
    }

    let env = Environment {
        id: Uuid::new_v4().to_string(),
        app_id: app.id,
        name: name.to_string(),
        created_at: now(),
    };
    sqlx::query("INSERT INTO environments (id, app_id, name, created_at) VALUES (?, ?, ?, ?)")
        .bind(&env.id)
        .bind(&env.app_id)
        .bind(&env.name)
        .bind(&env.created_at)
        .execute(&state.db)
        .await?;
    Ok((StatusCode::CREATED, Json(env)))
}

pub async fn list_envs(State(state): State<AppState>, Path(app_id): Path<String>) -> ApiResult<Json<Vec<Environment>>> {
    let app = find_app(&state, &app_id).await?;
    let envs = sqlx::query_as::<_, Environment>("SELECT * FROM environments WHERE app_id = ? ORDER BY created_at")
        .bind(&app.id)
        .fetch_all(&state.db)
        .await?;
    Ok(Json(envs))
}
